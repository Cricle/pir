//! Session management, byte-interoperable with upstream pi
//! (`packages/coding-agent/src/core/session-manager.ts`).
//!
//! A session is one append-only JSONL file stored under
//! `<agent-dir>/sessions/<encoded-cwd>/<ISO-timestamp>_<session-id>.jsonl`
//! (the agent dir defaults to `~/.pi/agent`, overridable via
//! `PIR_CODING_AGENT_DIR`; the whole directory is overridable via
//! `PIR_SESSION_DIR`). Line 1 is the session header
//! (`{"type":"session","version":3,...}`); every following line is one entry
//! tagged by `type`, forming a tree through `id`/`parentId` with a moving
//! `leaf`. The file is created lazily on the first user or assistant message
//! so a prompt survives a failed first turn.
//!
//! This module replaces pir's former JSONL v4 transactional format (ported
//! from upstream's deleted `packages/agent` harness): sessions are no longer
//! byte-compatible with that lineage, only with upstream coding-agent.
//!
//! # Feature gate (`session`)
//!
//! The session *data plane* — [`types`], [`projection`], [`json_depth`], the
//! in-memory entry tree, and [`SessionManager`]'s append/branch/projection
//! API — is core: `AgentSession`, `compact` and the `pi_format` interop are
//! built on it and none of it needs a file.
//!
//! The *persistence plane* rides the `session` feature: the JSONL reader/
//! writer, session discovery, and [`tail_page`] (the `memmap2` reader). With
//! the feature off every file-backed constructor degrades cleanly:
//!
//! - [`SessionManager::create`] / [`SessionManager::create_with_id`] /
//!   [`SessionManager::in_memory`] still return a working manager, but it is
//!   **in-memory only** (`persist == false`, no session file) — the run and its
//!   transcript are fully functional and simply not written to disk;
//! - [`SessionManager::open`], [`open_with`](SessionManager::open_with),
//!   [`open_paged`](SessionManager::open_paged) and
//!   [`fork_from_source`](SessionManager::fork_from_source) return the typed
//!   [`SESSION_PERSISTENCE_DISABLED`] error (there is no file to read);
//! - [`SessionManager::continue_recent`] starts a fresh in-memory session;
//! - [`SessionManager::list_sessions`] / [`find_session_by_id`](SessionManager::find_session_by_id)
//!   report "no saved sessions" (and log the disabled notice).
//!
//! Nothing silently claims success: a caller that asked for a file gets either
//! a fake-free in-memory manager with `session_file() == None` or the typed
//! error, never a path that is never written.
//!
//! The residual JSONL parser helpers stay compiled when the feature is off so
//! this file keeps its single-source layout; they are unreachable then, hence
//! the conditional `dead_code` allowance below.

#![cfg_attr(not(feature = "session"), allow(dead_code))]

pub mod json_depth;
mod paged_context;
pub mod projection;
// Session-selector search (upstream
// `modes/interactive/components/session-selector-search.ts`): token/phrase/
// regex parsing plus tiered exact/fuzzy scoring over id/name/cwd and every
// user/assistant message.
// Lightweight recorded model/thinking projection shared by the SDK, print
// and rpc attach paths (the latter two compile without the `sdk` feature).
/// The fuzzy-alignment scoring kernel shared with `pir_tui::fuzzy`.
pub mod fuzzy_score;
pub mod recorded_settings;
pub mod search;
// Retention / garbage collection for persisted session files (P0-4).
pub mod retention;
// The tail-first memory-mapped reader (`memmap2`) is the only persistence
// piece that needs an external crate; it rides the `session` feature.
#[cfg(feature = "session")]
pub mod page_cache;
#[cfg(feature = "session")]
pub mod tail_page;
// The on-disk session record types live in `pir-ai-types` so `pir-durable`
// can read them without depending on the engine; re-exported at the historical
// `crate::session_manager::types` path.
pub use pir_ai_types::session::types;

#[cfg(feature = "session")]
pub use page_cache::{
    CachedTailPage, PageCache, PageCacheKey, PageCacheStats, DEFAULT_PAGE_CACHE_BYTES,
    DEFAULT_PAGE_CACHE_PAGES,
};
pub use paged_context::PagedPromptContext;
pub use projection::ProjectionEntryFragments;
pub use projection::{
    build_context_entries, build_projection_entry_meta, build_session_projection,
    projected_message_count, session_entry_to_context_messages, ProjectedSessionEntry,
    SessionProjection,
};
#[cfg(feature = "session")]
pub use tail_page::{
    SessionTailPage, TailPageStats, DEFAULT_TAIL_PAGE_BYTES, DEFAULT_TAIL_PAGE_ENTRIES,
};

// `session`-off twins for the two page caps. `SessionManager::open_paged` keeps
// its signature in the no-feature build (it reports the typed
// [`SESSION_PERSISTENCE_DISABLED`] error instead of returning a page), and its
// callers still pass these caps as arguments: `open_session_tail_first` in
// `coding_agent::session_resolve` and the SDK's `next_older_page`. A
// "disabled" value here would be a behaviour lie — the constants are call
// arguments, not behaviour — so the stub keeps the real defaults, identical to
// `tail_page.rs` (512 KiB / 1024 entries).
#[cfg(not(feature = "session"))]
pub const DEFAULT_TAIL_PAGE_BYTES: usize = 512 * 1024;

#[cfg(not(feature = "session"))]
pub const DEFAULT_TAIL_PAGE_ENTRIES: usize = 1024;

/// `session`-feature-off stand-in for [`tail_page::SessionTailPage`]: the type
/// the static signatures (`read_older_page`, the TUI's load-more fallback) name,
/// with the same shape but no mapping and no parsing. Every constructor returns
/// `None`, so a caller's `let Some(page) = ... else { return }` takes its
/// existing "no more pages" branch.
#[cfg(not(feature = "session"))]
#[derive(Debug)]
pub struct SessionTailPage;

#[cfg(not(feature = "session"))]
impl SessionTailPage {
    /// Always `None`: tail pages need the `memmap2` reader this build omits.
    pub fn open(
        _path: &Path,
        _max_bytes: usize,
        _max_entries: usize,
    ) -> crate::Result<Option<Self>> {
        Ok(None)
    }

    /// Always `None` (see [`Self::open`]).
    pub fn open_window(
        _path: &Path,
        _end: Option<u64>,
        _max_bytes: usize,
        _max_entries: usize,
    ) -> crate::Result<Option<Self>> {
        Ok(None)
    }

    /// Always `None`: a stub page always started at the file start.
    pub fn extend(&self, _max_bytes: usize, _max_entries: usize) -> crate::Result<Option<Self>> {
        Ok(None)
    }

    /// No entries: nothing was parsed.
    pub fn entries(&self) -> &[Arc<FileEntry>] {
        &[]
    }

    /// No unparsed lines: nothing was parsed.
    pub fn unparsed_lines(&self) -> &[String] {
        &[]
    }

    /// No header.
    pub fn header(&self) -> Option<&SessionHeader> {
        None
    }

    /// No header.
    pub fn file_header(&self) -> Option<SessionHeader> {
        None
    }

    /// No session id.
    pub fn session_id(&self) -> Option<&str> {
        None
    }

    /// No name.
    pub fn session_name(&self) -> Option<String> {
        None
    }

    /// Zero-length page.
    pub fn page_start(&self) -> u64 {
        0
    }

    /// Zero-length file.
    pub fn file_len(&self) -> u64 {
        0
    }

    /// Zero-length window.
    pub fn window_end(&self) -> u64 {
        0
    }

    /// No entries.
    pub fn oldest_entry(&self) -> Option<&Arc<FileEntry>> {
        None
    }

    /// No leaf.
    pub fn leaf_id(&self) -> Option<&str> {
        None
    }

    /// No compaction entry.
    pub fn contains_compaction_entry(&self) -> bool {
        false
    }
}
pub use retention::{
    format_prune_report, is_durable_task_store_root, plan_session_prune, plan_session_prune_report,
    prune_session_dir, prune_sessions_root, resolve_all_prune_root, same_path, scan_session_files,
    scan_session_files_with_notices, session_sidecar_paths, task_pointer_target, PlannedPrune,
    PrunePlan, PruneReason, PruneReport, SessionFileInfo, SessionRetentionPolicy,
};
pub use types::{
    assert_valid_session_id, iso_from_ms, ms_from_iso, new_entry_id, new_session_id,
    BranchSummaryEntry, CompactionEntry, ContextEditEntry, ContextEditReplacement, CustomEntry,
    CustomMessageEntry, FileEntry, LabelEntry, MessageEntry, ModelChangeEntry, SessionHeader,
    SessionInfoEntry, StoredBashExecutionMessage, StoredMessage, StoredSystemMessage,
    ThinkingLevelChangeEntry, UsageEntry, CURRENT_SESSION_VERSION,
};

use std::cell::Cell;
use std::collections::{BTreeMap, HashMap};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::SystemTime;

use pir_ai_types::paths::resolve_path_str_with as resolve_path_str_with_inner;
use pir_ai_types::util::now_ms;
use pir_ai_types::{Message, Usage};
use serde_json::Value as JsonValue;

/// Trait imports for line writes and the activity-tail read.
use std::io::Write as _;
use std::io::{Read as _, Seek as _, SeekFrom};

/// The error every file-backed constructor returns when the `session` feature
/// is off: the in-memory data plane still works, but there is no JSONL reader/
/// writer in this build, so asking to open, resume or fork a session FILE can
/// only be answered honestly.
pub const SESSION_PERSISTENCE_DISABLED: &str =
    "session persistence is disabled in this build (the `session` cargo feature is off); \
     new sessions run in memory only";

/// Upper bound for the header line read during discovery (mirrors upstream's
/// `MAX_SESSION_HEADER_SCAN_BYTES`).
const SESSION_HEADER_SCAN_BYTES: u64 = 1024 * 1024;

/// Sentinel prefix of the lazy selector-search corpus descriptor stored in
/// [`SessionSummary::all_messages_text`] (R1-L3-013).
///
/// The listing phase no longer joins every user/assistant message into one
/// `String` per session: it stores a descriptor of the form
/// `<prefix><mtime-nanos-hex>:<file-len-hex>\0<path>` instead, so the corpus
/// bytes only exist while a search actually scans that session. The NUL
/// separator cannot occur in a filesystem path, and a real corpus containing
/// NUL is JSON-escaped (`\u0000`) in the session file, so a corpus cannot
/// collide with a legitimate descriptor prefix in practice.
pub const LAZY_SESSION_CORPUS_PREFIX: &str = "\u{0}pir-lazy-session-corpus\u{0}";

thread_local! {
    /// Test seam (R1-L3-013): message-text bytes materialized into the
    /// `all_messages_text` of summaries returned by a listing on this thread.
    /// The pre-fix listing stored every session's full corpus here; the lazy
    /// listing stores zero message text (only descriptors).
    static SESSION_LISTING_CORPUS_BYTES: Cell<u64> = const { Cell::new(0) };
    /// Test seam (R1-L3-013): bytes of `all_messages_text` copied by
    /// [`SessionManager::filter_sessions_by_cwd`] on this thread. With lazy
    /// descriptors this is a few hundred bytes per matching session instead of
    /// a full corpus copy.
    static SESSION_FILTER_CORPUS_BYTES: Cell<u64> = const { Cell::new(0) };
}

/// Message-text bytes materialized into listed summaries on this thread since
/// the last reset (test/profiling probe, R1-L3-013).
#[doc(hidden)]
pub fn session_listing_corpus_bytes() -> u64 {
    SESSION_LISTING_CORPUS_BYTES.with(Cell::get)
}

/// Reset [`session_listing_corpus_bytes`] (test probe).
#[doc(hidden)]
pub fn reset_session_listing_corpus_bytes() {
    SESSION_LISTING_CORPUS_BYTES.with(|bytes| bytes.set(0));
}

/// Bytes of `all_messages_text` copied by
/// [`SessionManager::filter_sessions_by_cwd`] on this thread since the last
/// reset (test/profiling probe, R1-L3-013).
#[doc(hidden)]
pub fn session_filter_corpus_bytes() -> u64 {
    SESSION_FILTER_CORPUS_BYTES.with(Cell::get)
}

/// Reset [`session_filter_corpus_bytes`] (test probe).
#[doc(hidden)]
pub fn reset_session_filter_corpus_bytes() {
    SESSION_FILTER_CORPUS_BYTES.with(|bytes| bytes.set(0));
}

/// Session files opened by [`SessionManager::list_sessions`] since the last
/// reset, a `#[doc(hidden)]` test seam pinning "one read per file": the
/// pre-fix listing opened every file twice (header scan + peek scan).
static SESSION_LIST_FILE_READS: AtomicU64 = AtomicU64::new(0);

/// Number of session files [`SessionManager::list_sessions`] has opened
/// (test/profiling probe).
#[doc(hidden)]
pub fn session_list_file_reads() -> u64 {
    SESSION_LIST_FILE_READS.load(Ordering::Relaxed)
}

/// Reset [`session_list_file_reads`] (test probe).
#[doc(hidden)]
pub fn reset_session_list_file_reads() {
    SESSION_LIST_FILE_READS.store(0, Ordering::Relaxed);
}

/// Per-session-directory form of [`session_list_file_reads`]: files opened
/// under `session_dir` since the last [`reset_session_list_file_reads_in`].
///
/// The counter above is PROCESS-GLOBAL, so two tests that list different
/// directories in one binary cannot both assert exact counts (each keeps
/// resetting the other's tally) — the reason the callers used to serialize
/// themselves behind an env lock. Keying by directory makes each caller's
/// count its own: a test that owns its scratch session dir gets an exact,
/// repeatable number with no lock, and production pays one map entry per
/// directory listed by the probe-enabled build only.
static SESSION_LIST_FILE_READS_BY_DIR: std::sync::Mutex<std::collections::BTreeMap<PathBuf, u64>> =
    std::sync::Mutex::new(std::collections::BTreeMap::new());

/// Whether anyone armed the per-directory counter. `reset_…_in` sets it and
/// nothing clears it: an unarmed build pays ONE relaxed atomic load per
/// listed file and touches no path or lock, so the production listing path
/// is unchanged (the probe is only ever armed by tests).
static SESSION_LIST_FILE_READS_BY_DIR_ARMED: std::sync::atomic::AtomicBool =
    std::sync::atomic::AtomicBool::new(false);

/// Number of session files [`SessionManager::list_sessions`] has opened under
/// `session_dir` (test/profiling probe; see
/// [`session_list_file_reads_in`]).
#[doc(hidden)]
pub fn session_list_file_reads_in(session_dir: impl AsRef<Path>) -> u64 {
    SESSION_LIST_FILE_READS_BY_DIR
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .get(&normalize_session_dir_key(session_dir.as_ref()))
        .copied()
        .unwrap_or(0)
}

/// Reset the per-directory counter for `session_dir` and arm the probe (test
/// probe).
#[doc(hidden)]
pub fn reset_session_list_file_reads_in(session_dir: impl AsRef<Path>) {
    SESSION_LIST_FILE_READS_BY_DIR_ARMED.store(true, Ordering::Relaxed);
    let key = normalize_session_dir_key(session_dir.as_ref());
    SESSION_LIST_FILE_READS_BY_DIR
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .insert(key, 0);
}

/// Canonical key for the per-directory counter. Both forms of the same dir
/// must map to ONE entry, so the counter follows the resolved directory when
/// that is possible and falls back to the raw path when it is not (a dir the
/// caller just created is resolvable; one that is gone still needs a stable
/// key for the reset-then-assert pattern).
fn normalize_session_dir_key(dir: &Path) -> PathBuf {
    std::fs::canonicalize(dir).unwrap_or_else(|_| dir.to_path_buf())
}

/// Bump the per-directory listing counter for `dir` (see
/// [`session_list_file_reads_in`]).
fn record_session_list_file_read_in(dir: &Path) {
    if !SESSION_LIST_FILE_READS_BY_DIR_ARMED.load(Ordering::Relaxed) {
        return;
    }
    let key = normalize_session_dir_key(dir);
    let mut counts = SESSION_LIST_FILE_READS_BY_DIR
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    *counts.entry(key).or_insert(0) += 1;
}

/// Session files opened by [`SessionManager::list_session_headers`] since the
/// last reset. Kept SEPARATE from [`session_list_file_reads`] so a consumer
/// (the server registry) can prove it took the header-only path instead of
/// the full message-peek listing.
static SESSION_HEADER_LIST_FILE_READS: AtomicU64 = AtomicU64::new(0);

/// Number of session files [`SessionManager::list_session_headers`] has
/// opened (test/profiling probe).
#[doc(hidden)]
pub fn session_header_list_file_reads() -> u64 {
    SESSION_HEADER_LIST_FILE_READS.load(Ordering::Relaxed)
}

/// Reset [`session_header_list_file_reads`] (test probe).
#[doc(hidden)]
pub fn reset_session_header_list_file_reads() {
    SESSION_HEADER_LIST_FILE_READS.store(0, Ordering::Relaxed);
}

/// Injected stall for the NEXT header-only listing of one directory
/// (test/profiling seam; always `None` in production). Matching on the
/// directory keeps concurrently running tests from consuming each other's
/// stall.
static SESSION_HEADER_LIST_STALL: std::sync::Mutex<Option<(PathBuf, std::time::Duration)>> =
    std::sync::Mutex::new(None);

/// Stall the next header-only listing of `session_dir` (test seam; see
/// [`SessionManager::list_session_headers`]). The sleep runs on whatever
/// thread performs the scan, so callers can prove the scan does not hold an
/// async registry lock or a runtime worker.
#[doc(hidden)]
pub fn stall_next_session_header_listing_for_test(
    session_dir: impl AsRef<Path>,
    stall: std::time::Duration,
) {
    let mut slot = SESSION_HEADER_LIST_STALL
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    *slot = Some((session_dir.as_ref().to_path_buf(), stall));
}

fn take_session_header_listing_stall(session_dir: &Path) -> Option<std::time::Duration> {
    let mut slot = SESSION_HEADER_LIST_STALL
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    match slot.as_ref() {
        Some((path, _)) if path == session_dir => slot.take().map(|(_, stall)| stall),
        _ => None,
    }
}

// ---------------------------------------------------------------------------
// Directory layout (upstream `config.ts` + `session-manager.ts`)
// ---------------------------------------------------------------------------

/// The agent config directory (upstream `getAgentDir`): delegates to the
/// single source of truth — `pir_ai_types::paths::agent_dir()`, honoring
/// `$PIR_AGENT_DIR` → `$PIR_CODING_AGENT_DIR` → `$PI_CODING_AGENT_DIR`, else
/// `~/.pi/agent`. Keeping this a thin alias preserves the module's public API
/// (discovery and the SDK resolve session dirs through it).
pub fn agent_dir() -> PathBuf {
    pir_ai_types::paths::agent_dir()
}

/// The home directory (`USERPROFILE` on Windows, `HOME` elsewhere).
pub fn home_dir() -> Option<PathBuf> {
    std::env::var_os("USERPROFILE")
        .filter(|value| !value.is_empty())
        .or_else(|| std::env::var_os("HOME").filter(|value| !value.is_empty()))
        .map(PathBuf::from)
}

/// `<agent-dir>/sessions` (upstream `getSessionsDir`).
pub fn sessions_dir() -> PathBuf {
    sessions_dir_in(&agent_dir())
}

/// `<agent-dir>/sessions` for an EXPLICIT agent directory (D1): a live session
/// scopes its session-root listings to the directory it was built with instead
/// of re-resolving the process environment on every read. `agent_dir` is the
/// caller's already-resolved value; this function never reads the environment.
pub fn sessions_dir_in(agent_dir: &Path) -> PathBuf {
    agent_dir.join("sessions")
}

/// Resolve a path to an absolute, lexically normalized string against an
/// EXPLICIT `home` and `cwd`.
///
/// Compatibility wrapper around [`pir_ai_types::paths::resolve_path_str_with`],
/// which owns the resolver used by the JS runtime and the session manager.
pub fn resolve_path_str_with(path: &str, home: Option<&Path>, cwd: &Path) -> String {
    resolve_path_str_with_inner(path, home, cwd)
}

/// [`resolve_path_str_with`] against the ambient process state: [`home_dir`]
/// and `std::env::current_dir()` (falling back to `.`). The ambient reads
/// live ONLY here (upstream `resolvePath` resolves against `process.cwd()`);
/// this is the documented boundary wrapper kept for external callers, while
/// [`resolve_path_str_with`] lets tests and callers with explicit values
/// resolve without touching the process environment.
pub fn resolve_path_str(path: &str) -> String {
    let home = home_dir();
    let cwd = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."));
    resolve_path_str_with(path, home.as_deref(), &cwd)
}

/// Compare two [`resolve_path_str`] results with the platform's path identity.
///
/// The inputs are already absolute and lexically normalized (separators and
/// `.`/`..`), so the only platform difference left is case: Windows filesystems
/// (NTFS, the shell) treat `C:\Proj` and `c:\proj` as the same directory, so
/// the comparison folds case there. POSIX paths stay byte-for-byte distinct —
/// a case-insensitive filesystem mounted on POSIX is not assumed.
///
/// This is the one path-identity rule the session cwd filters use
/// (`session_cwd_matches`, `filter_sessions_by_cwd`,
/// [`is_default_session_dir`], `session_resolve::cwd_matches`).
pub fn resolved_paths_equal(a: &str, b: &str) -> bool {
    #[cfg(windows)]
    {
        a == b || a.to_lowercase() == b.to_lowercase()
    }
    #[cfg(not(windows))]
    {
        a == b
    }
}

/// Whether `session_dir` is the DEFAULT per-cwd session directory for `cwd`
/// (`<agent-dir>/sessions/<encoded-cwd>`, upstream
/// `getDefaultSessionDirPath`).
///
/// Upstream's session discovery only applies the header-cwd filter to a
/// CUSTOM session dir (`filterCwd = sessionDir !== undefined && dir !==
/// getDefaultSessionDirPath(cwd)` in `SessionManager.list`, `continueRecent`
/// and `findById`): the default dir is already cwd-encoded, so every session
/// in it belongs to this cwd no matter how the header spells the path. That
/// makes the filter unnecessary there — and on Windows it is actively wrong,
/// because the same directory can be recorded as `C:\Proj` and later
/// addressed as `c:\proj`.
pub fn is_default_session_dir(session_dir: &Path, cwd: &str) -> bool {
    resolved_paths_equal(
        &resolve_path_str(&session_dir.to_string_lossy()),
        &resolve_path_str(&default_session_dir_path(cwd).to_string_lossy()),
    )
}

/// Classify a requested session directory against the cwd's default — the
/// `this.customSessionDir = customSessionDir && !pathsEqual(customSessionDir,
/// defaultSessionDir) ? normalizePath(customSessionDir) : undefined` step of
/// the upstream constructor (`session-manager.ts:1027-1031`, v1.8.0).
///
/// `None` means default storage: the requested directory is empty, or it
/// addresses the cwd's own default (possibly under a different spelling —
/// [`resolved_paths_equal`] handles case and separator differences).
fn custom_session_dir_of(cwd: &str, session_dir: &Path) -> Option<PathBuf> {
    if session_dir.as_os_str().is_empty() {
        return None;
    }
    if is_default_session_dir(session_dir, cwd) {
        return None;
    }
    Some(resolve_path_str(&session_dir.to_string_lossy()).into())
}

/// Encode a resolved cwd into a safe directory name (upstream
/// `getDefaultSessionDirPath`): strip exactly ONE leading separator, map the
/// remaining `/`, `\`, `:` to `-`, and wrap in `--...--`.
pub fn encode_cwd_dir_name(resolved_cwd: &str) -> String {
    let stripped = resolved_cwd
        .strip_prefix(['/', '\\'])
        .unwrap_or(resolved_cwd);
    let safe: String = stripped
        .chars()
        .map(|c| match c {
            '/' | '\\' | ':' => '-',
            other => other,
        })
        .collect();
    format!("--{safe}--")
}

/// The default session directory for a cwd (upstream
/// `getDefaultSessionDirPath`): `<agent-dir>/sessions/<encoded-cwd>`.
pub fn default_session_dir_path(cwd: &str) -> PathBuf {
    default_session_dir_path_in(&agent_dir(), cwd)
}

/// [`default_session_dir_path`] against an EXPLICIT agent directory: the same
/// layout under the caller's directory instead of the process-resolved one.
/// A caller that owns its agent dir (the TUI's per-scenario seam, an embedder)
/// compares paths without re-pointing the process environment.
pub fn default_session_dir_path_in(agent_dir: &Path, cwd: &str) -> PathBuf {
    sessions_dir_in(agent_dir).join(encode_cwd_dir_name(&resolve_path_str(cwd)))
}

/// Compute and create the default session directory for a cwd (upstream
/// `getDefaultSessionDir`).
pub fn default_session_dir(cwd: &str) -> PathBuf {
    let dir = default_session_dir_path(cwd);
    if !dir.exists() {
        let _ = std::fs::create_dir_all(&dir);
    }
    dir
}

// ---------------------------------------------------------------------------
// Session summary (listing)
// ---------------------------------------------------------------------------

/// A session discovered in a session directory (the pir counterpart of the
/// upstream `SessionInfo` discovery record, session-manager.ts:229-243).
/// Field population mirrors upstream `buildSessionInfo` (799-882): `name`
/// from the latest `session_info` entry, `first_message` the first user
/// message text, `message_count` every `message` entry, and
/// `parent_session_path` the header's `parentSession`.
///
/// `all_messages_text` is the selector-search corpus *source*, not
/// necessarily the corpus itself (R1-L3-013): a listing stores only a small
/// lazy descriptor (session file path plus its listing fingerprint) and the
/// search code streams the file on the first corpus-scanning query. This
/// keeps a directory of large sessions from keeping every full transcript
/// corpus resident at once. Summaries built by callers/tests may still carry
/// the literal corpus text, which search matches directly.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SessionSummary {
    pub path: PathBuf,
    pub id: String,
    pub cwd: String,
    /// User-defined display name from the latest `session_info` entry
    /// (`None` when the session carries none).
    pub modified: SystemTime,
    /// User-defined display name from the latest `session_info` entry
    /// (upstream `SessionInfo.name`).
    pub name: Option<String>,
    /// Text of the first user message in the file, or `"(no messages)"` like
    /// upstream when the session carries none.
    pub first_message: String,
    /// The selector-search corpus source (upstream `SessionInfo.allMessagesText`).
    /// A listing fills this with a lazy descriptor (see
    /// [`lazy_session_corpus_path`]) instead of the full joined text; search
    /// resolves it by streaming the file on demand, so a query still hits a
    /// message from any point in the conversation. Explicitly-built summaries
    /// (tests, in-memory callers) may pass the literal corpus text.
    pub all_messages_text: String,
    /// Number of `message` entries in the file (upstream `messageCount`).
    pub message_count: usize,
    /// Parent session path from the header (upstream `parentSessionPath`),
    /// for forked/branched sessions.
    pub parent_session_path: Option<String>,
}

/// A header-only listing row ([`SessionManager::list_session_headers`]): the
/// discovery data a session registry needs to merge on-disk sessions into its
/// metadata list. Unlike [`SessionSummary`] it carries NO first-message text,
/// message count, or search corpus — the scan never deserializes message
/// lines, so listing a directory of large sessions stays cheap.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SessionHeaderSummary {
    pub path: PathBuf,
    pub id: String,
    pub cwd: String,
    pub modified: SystemTime,
    /// Latest `session_info` display name (`None` when none was recorded).
    pub name: Option<String>,
}

/// Disk usage of one session directory (see
/// [`SessionManager::disk_usage`]): the number of `.jsonl` session files and
/// their combined size. Computed from directory metadata only — no file
/// content is read.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct SessionDiskUsage {
    /// Number of `*.jsonl` regular files in the directory.
    pub sessions: usize,
    /// Combined length of those files in bytes.
    pub bytes: u64,
}

/// A progress callback for [`SessionManager::list_sessions_cancellable`]
/// (upstream `SessionListProgress`, session-manager.ts:884-890): number of
/// files processed, the candidate total, and — on the periodic publishes
/// (the first file, every [`SESSION_LIST_PUBLISH_INTERVAL`], and the last) —
/// the sessions loaded so far, sorted by activity.
pub type SessionListProgress<'a> = dyn FnMut(usize, usize, Option<&[SessionSummary]>) + 'a;

/// How many loaded files pass between periodic partial-listing publishes
/// (upstream `CURRENT_SESSION_LIST_PUBLISH_INTERVAL`).
pub const SESSION_LIST_PUBLISH_INTERVAL: usize = 10;

/// Bounded concurrency for the per-file listing reads (upstream
/// `MAX_CONCURRENT_SESSION_INFO_LOADS`, session-manager.ts:891): at most this
/// many session files are read at once by
/// [`SessionManager::list_sessions_concurrent`].
#[cfg(feature = "session")]
const MAX_CONCURRENT_SESSION_INFO_LOADS: usize = 10;

/// Candidate count at which [`SessionManager::list_sessions_cancellable`]
/// switches from its sequential loop to the worker pool. Below it the listing
/// keeps the exact pre-existing behavior (one file at a time, one progress
/// call per file in file order, the cancel signal polled before every file)
/// and spawns no thread, so tiny directories are untouched.
#[cfg(feature = "session")]
const CONCURRENT_LISTING_MIN_FILES: usize = 64;

/// Result of a cancellable session listing
/// ([`SessionManager::list_sessions_cancellable`]).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SessionListOutcome {
    /// Sessions discovered so far, most recently modified first. A cancelled
    /// scan returns the partial list (never a misleading empty one).
    pub sessions: Vec<SessionSummary>,
    /// Whether the scan stopped early because the cancel signal asked for it
    /// (upstream `AbortSignal` `throwIfAborted`).
    pub cancelled: bool,
}

/// Parse one JSONL line into a file entry; malformed lines are skipped
/// (upstream `parseSessionEntryLine`, which repairs `"content": null` and a
/// string message content so the entry survives instead of being dropped from
/// the projection).
fn parse_entry_line(line: &str) -> Option<FileEntry> {
    if line.trim().is_empty() {
        return None;
    }
    // Fast path: a well-formed line deserializes STRAIGHT into the entry.
    // The former shape always materialized the whole line as a
    // `serde_json::Value` and then converted that tree into `FileEntry` — the
    // JSON tree (one `String` per key, one map per object) existed only to be
    // immediately walked again. Only lines the repairs actually rewrite (a
    // `null`/string `content`, which the typed shape rejects) take the slow
    // path below, so the parsed result is identical.
    if let Ok(entry) = serde_json::from_str::<FileEntry>(line) {
        return Some(entry);
    }
    let mut value: serde_json::Value = serde_json::from_str(line).ok()?;
    repair_null_message_content(&mut value);
    normalize_string_message_content(&mut value);
    serde_json::from_value(value).ok()
}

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
fn normalize_string_message_content(value: &mut serde_json::Value) {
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
fn repair_null_message_content(value: &mut serde_json::Value) {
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
struct LoadedSessionFile {
    /// Raw text of lines that FAILED to parse, aligned with [`Self::parsed`]
    /// (`None` where the line parsed or was blank). The loader no longer keeps
    /// every line: a 100 MB session used to hold a second full copy of the file
    /// in a `Vec<String>` while parsing.
    unparsed_raw: Vec<Option<String>>,
    /// Parse outcome per line (`None` for blank and unparseable lines), already
    /// in the manager's final `Arc` form.
    ///
    /// MEMORY SHAPE: the parsed entries are wrapped exactly once, DURING the
    /// parse, instead of landing in an intermediate `Vec<Option<FileEntry>>`
    /// and being moved into a second `Arc` buffer afterwards. On a full open
    /// that intermediate table was `size_of::<Option<FileEntry>>()` (664 B at
    /// the time of writing) per line — a multi-hundred-KB block whose only
    /// purpose was to be walked once into `Arc::new`.
    parsed: Vec<Option<Arc<FileEntry>>>,
    /// Raw text of non-blank lines that failed to parse.
    unparsed_lines: Vec<String>,
    /// True when the final line lacked a `\n` (upstream's non-empty `pending`).
    torn_tail: bool,
    /// True when the first parsed entry is a session header (upstream's
    /// `loadEntriesFromFile` validation).
    header_valid: bool,
}

impl LoadedSessionFile {
    /// Parsed entries in file order, MOVED out of the parse result.
    ///
    /// INVARIANT (move, not clone): every element already is the manager's
    /// `Arc<FileEntry>` handle, so this is a pointer move — no entry, message
    /// body or tool result is duplicated here.
    fn into_shared_entries(self) -> Vec<Arc<FileEntry>> {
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
const MAX_SESSION_LINE_BYTES: usize = 256 * 1024 * 1024;

/// Upper bound for one line while building a session listing
/// ([`SessionManager::list_sessions`] / [`SessionManager::list_session_headers`]).
///
/// A listing only needs the entry tag, the message role and small metadata
/// from a line. The full 256 MiB entry cap is the loader contract; paying it
/// here made a directory with one multi-hundred-MiB single-line session
/// allocate the whole line (growing `Vec` plus JSON string) just to count one
/// message. Over-cap lines are still consumed and counted from their retained
/// prefix, so `message_count` stays exact while listing memory stays bounded.
const LISTING_PEEK_LINE_BYTES: usize = 1024 * 1024;

/// Read-buffer size for a listing's per-file reader. The listing scans the
/// file for message tags (`fill_buf` chunks); a large buffer cuts the syscall
/// and loop count on a multi-hundred-MiB single-line session. 1 MiB matches
/// the loader's streaming buffer; the per-file allocation is transient and
/// released before the next candidate, while the listing's retained peak is
/// still bounded by [`LISTING_PEEK_LINE_BYTES`].
const LISTING_READ_BUFFER_SIZE: usize = 1024 * 1024;

/// Pick a per-file read buffer for a listing. Small session headers do not
/// need a 1 MiB allocation per candidate; a directory with hundreds of tiny
/// sessions otherwise allocates hundreds of MiB in total just to read headers.
/// Large files get the full buffer because the scan is dominated by one or a
/// few multi-MiB lines.
fn listing_read_buffer_size(file_len: u64) -> usize {
    const SMALL: usize = 8 * 1024;
    const MEDIUM: usize = 64 * 1024;
    if file_len >= 8 * 1024 * 1024 {
        LISTING_READ_BUFFER_SIZE
    } else if file_len >= 256 * 1024 {
        MEDIUM
    } else {
        SMALL
    }
}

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
const PREFIX_SCAN_BUFFER_SIZE: usize = 64 * 1024;

/// Decode one session line, borrowing from `raw` when it is valid UTF-8 and
/// falling back to the lossy decode (upstream `StringDecoder`) — counting the
/// lossy lines — when it is not. One validation pass per line: the former
/// shape probed `from_utf8(..).is_err()` and then decoded again.
fn decode_session_line<'a>(raw: &'a [u8], lossy_lines: &mut usize) -> std::borrow::Cow<'a, str> {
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
fn repair_missing_trailing_newline(path: &Path) -> crate::Result<()> {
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

fn note_turn_entry_lookup_scan() {
    TURN_ENTRY_LOOKUP_SCANS.with(|state| {
        let (entries, builds) = state.get();
        state.set((entries.saturating_add(1), builds));
    });
}

fn note_turn_entry_lookup_path_build() {
    TURN_ENTRY_LOOKUP_SCANS.with(|state| {
        let (entries, builds) = state.get();
        state.set((entries, builds.saturating_add(1)));
    });
}

fn reset_turn_entry_lookup_scans() {
    TURN_ENTRY_LOOKUP_SCANS.with(|state| state.set((0, 0)));
}

fn turn_entry_lookup_scans() -> (usize, usize) {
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
fn find_session_newline(slice: &[u8]) -> Option<usize> {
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
fn load_entries_from_file_mapped(path: &Path) -> crate::Result<Option<LoadedSessionFile>> {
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
    let mut unparsed_raw: Vec<Option<String>> = Vec::with_capacity(line_capacity);
    let mut unparsed_lines: Vec<String> = Vec::new();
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
            let owned = text.into_owned();
            unparsed_raw.push(Some(owned.clone()));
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
                push_line(&map[start..end]);
                start = end + 1;
            }
            None => {
                // The final line has no newline: parse it exactly like the
                // streaming loader's `pending` tail and mark it torn.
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

fn load_entries_from_file(path: &Path) -> crate::Result<LoadedSessionFile> {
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
    let mut unparsed_raw: Vec<Option<String>> = Vec::with_capacity(estimated_entries);
    let mut unparsed_lines: Vec<String> = Vec::new();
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
                let owned = text.into_owned();
                unparsed_raw.push(Some(owned.clone()));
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
            anyhow::bail!(
                "Session entry line exceeds {MAX_SESSION_LINE_BYTES}-byte limit: {}",
                path.display()
            );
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
            let owned = text.into_owned();
            unparsed_raw.push(Some(owned.clone()));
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
const UNPARSED_LINE_WARN_LIMIT: usize = 5;

/// One-line preview of a raw session line for a warning message (PIR-BIN-092):
/// trimmed and character-capped so a 256 MiB line cannot flood the log.
fn unparsed_line_preview(raw: &str) -> String {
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
fn warn_unparsed_lines(path: &Path, unparsed_raw: &[Option<String>]) {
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
fn finish_loaded_session(
    path: &Path,
    parsed: Vec<Option<Arc<FileEntry>>>,
    unparsed_raw: Vec<Option<String>>,
    unparsed_lines: Vec<String>,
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
const EMPTY_SESSION_READ_ATTEMPTS: usize = 100;
const EMPTY_SESSION_READ_DELAY: std::time::Duration = std::time::Duration::from_millis(5);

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
const TRANSIENT_EMPTY_MTIME_GRACE: std::time::Duration = std::time::Duration::from_secs(2);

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
fn load_entries_retrying_transient_empties(path: &Path) -> crate::Result<LoadedSessionFile> {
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
fn looks_like_a_write_in_progress(path: &Path) -> bool {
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
fn read_session_header_bounded(path: &Path) -> crate::Result<Option<SessionHeader>> {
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
fn read_session_header_from_reader(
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
fn read_session_header_for_discovery(path: &Path) -> Option<SessionHeader> {
    read_session_header_bounded(path).ok().flatten()
}

/// The header+peek discovery payload of [`SessionManager::list_sessions`]
/// (upstream `buildSessionInfo`): the latest `session_info` name, the first
/// user message's text, the message count, and — only when explicitly
/// requested — the joined text of every user/assistant message (the
/// selector-search corpus). The listing itself passes `collect_corpus=false`
/// and stores a lazy descriptor instead (R1-L3-013).
struct SessionInfoPeek {
    name: Option<String>,
    first_message: String,
    all_messages_text: String,
    message_count: usize,
    /// Newest entry `timestamp` (unix millis) seen while peeking. Upstream
    /// `SessionInfo.modified` is the last in-file activity, not the file mtime
    /// (session-manager.ts:859-873).
    last_activity: Option<u64>,
}

/// The newest NUMERIC `timestamp` value on one JSONL line (unix millis).
///
/// Entry `timestamp` fields are ISO strings while the nested message
/// `timestamp` is the numeric activity clock (upstream `msg.timestamp`); the
/// scan therefore visits every occurrence and keeps the largest numeric one,
/// skipping the quoted ISO values. No JSON parse: a tool-result line can be
/// megabytes.
fn line_timestamp(line: &[u8]) -> Option<u64> {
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
const ACTIVITY_TAIL_BYTES: u64 = 256 * 1024;

fn session_last_activity(path: &Path, file_len: u64, fallback: SystemTime) -> SystemTime {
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
fn line_message_roles(line: &[u8]) -> (bool, bool) {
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
fn searchable_content_text(content: &[pir_ai_types::ContentBlock]) -> String {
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
fn line_has_entry_type(line: &[u8], expected: &str) -> bool {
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
fn read_bounded_line<R: std::io::BufRead>(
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
fn read_bounded_line_impl<R: std::io::BufRead>(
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
fn peek_session_info(reader: &mut impl std::io::BufRead) -> SessionInfoPeek {
    peek_session_info_mode(reader, MAX_SESSION_LINE_BYTES, true, false)
}

/// [`peek_session_info`] with an injectable line cap (test seam): the small
/// `max` exercises the over-cap discard path without a 256 MiB fixture.
fn peek_session_info_with_max(reader: &mut impl std::io::BufRead, max: usize) -> SessionInfoPeek {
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
fn peek_session_listing(reader: &mut impl std::io::BufRead) -> SessionInfoPeek {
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
fn peek_session_info_mode(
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
fn read_session_listing(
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
fn lazy_session_corpus_marker(path: &Path, modified: SystemTime, file_len: u64) -> String {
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
fn peek_session_name(reader: &mut impl std::io::BufRead) -> Option<String> {
    peek_session_name_with_max(reader, LISTING_PEEK_LINE_BYTES)
}

/// [`peek_session_name`] with an injectable line cap (test seam; see
/// [`peek_session_info_with_max`]).
fn peek_session_name_with_max(reader: &mut impl std::io::BufRead, max: usize) -> Option<String> {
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

/// One open for the header-only listing: bounded header scan, cwd filter,
/// then the session_info-only tail scan.
fn read_session_header_listing(
    path: &Path,
    resolved_cwd: Option<&str>,
    file_len: u64,
) -> Option<(SessionHeader, Option<String>)> {
    SESSION_HEADER_LIST_FILE_READS.fetch_add(1, Ordering::Relaxed);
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
    let name = peek_session_name(&mut reader);
    Some((header, name))
}

/// Whether a header cwd matches the reference cwd (upstream
/// `sessionCwdMatches`: resolved-path comparison, case-insensitive on Windows
/// — see [`resolved_paths_equal`]). Takes the header cwd borrowed: the
/// listings used to build a `Some(header.cwd.clone())` just to call this, one
/// `String` copy per candidate file.
fn session_cwd_matches(cwd: Option<&str>, resolved_cwd: &str) -> bool {
    cwd.filter(|value| !value.is_empty())
        .is_some_and(|value| resolved_paths_equal(&resolve_path_str(value), resolved_cwd))
}

/// The process working directory as a string (upstream `process.cwd()`).
fn current_cwd_string() -> String {
    std::env::current_dir()
        .map(|dir| dir.to_string_lossy().into_owned())
        .unwrap_or_else(|_| String::from("."))
}

/// Path of the most recent session file for `cwd`, if any (upstream
/// `findMostRecentSession`).
fn find_most_recent_session(session_dir: &Path, cwd: Option<&str>) -> Option<PathBuf> {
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

// ---------------------------------------------------------------------------
// SessionManager
// ---------------------------------------------------------------------------

/// Whether one entry makes the session a conversation (the file is created
/// only once a user or assistant message exists, upstream `_hasConversation`).
fn entry_is_conversation(entry: &FileEntry) -> bool {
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
fn json_row(line: &str) -> Vec<u8> {
    let mut row = Vec::with_capacity(line.len() + 1);
    row.extend_from_slice(line.as_bytes());
    row.push(b'\n');
    row
}

/// Write an ALREADY ENCODED JSONL row with ONE `write_all` call.
///
/// INVARIANT: `O_APPEND` atomicity applies per `write`, not per logical row.
/// Writing the JSON and the `\n` in two calls lets a concurrent appender of
/// the same session land a complete row between them, producing a permanently
/// unparseable interleaved line (the loader carries it as unparsed and the
/// migration refuses to write the file back).
fn write_json_row(writer: &mut impl std::io::Write, row: &[u8]) -> std::io::Result<()> {
    writer.write_all(row)
}

/// Write one JSONL row (`line` plus its trailing newline) with ONE
/// `write_all` call.
///
/// Shared by the create path and `persist_entry`'s append path, so the
/// counting-Writer seam below exercises the REAL append write (the append
/// path used to build its row inline, leaving the seam covering nothing).
fn write_json_line(writer: &mut impl std::io::Write, line: &str) -> std::io::Result<()> {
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

/// Cross-process writer-presence lock for one session transcript.
///
/// The lock is the deletion guard for retention: a live `.<name>.lock` tells
/// `prune_session_dir` that another process may still append. It is a
/// best-effort advisory lock (no `flock`): `create_new` makes acquisition
/// atomic, the file carries pid/token/timestamp/host/process-start, `Drop`
/// removes it only when the token still matches, and only a lock whose pid is
/// provably dead (and whose mtime is older than
/// [`retention::SESSION_LOCK_STALE_AFTER`]) may be reclaimed after a crash.
///
/// The lock's own mtime and the ownership read-back are maintained at
/// [`LOCK_REFRESH_INTERVAL`], not per persisted row: both consumers are
/// one-hour retention windows, so a one-minute cadence leaves a 60x margin
/// while removing an open+read+`set_times` from every append (the mtime is
/// read with a single `stat`, and a lock older than the cadence — a fresh
/// acquisition, an external backdate, a long-idle manager — is still
/// refreshed immediately).
const LOCK_REFRESH_INTERVAL: std::time::Duration = std::time::Duration::from_secs(60);

/// The session file's exclusive-writer lock.
///
/// `pub` because the engine's task runner (`coding_agent::task`) takes the same
/// lock when it appends to a transcript it did not create — the crate boundary
/// is why this can no longer be crate-private.
#[derive(Debug)]
pub struct SessionWriterLock {
    path: PathBuf,
    token: String,
    /// When this owner last read the lock file back ([`Self::still_owned`]).
    /// The probe is throttled to `LOCK_REFRESH_INTERVAL`: the file can only
    /// stop naming this owner through an external delete/replace (a live pid
    /// is never reclaimed), and every failed write re-arms the probe, so the
    /// throttle can never make a broken lock survive a write attempt.
    probed_at: Option<std::time::Instant>,
}

impl SessionWriterLock {
    fn acquire(session_file: &Path) -> Option<Self> {
        Self::acquire_at(retention::session_lock_path(session_file)?)
    }

    /// Acquire the lock at `lock_path`. `create_new` makes acquisition
    /// atomic; a live lock yields `None`, a stale one is reclaimed and
    /// retried.
    pub fn acquire_at(lock_path: PathBuf) -> Option<Self> {
        if let Some(parent) = lock_path.parent() {
            std::fs::create_dir_all(parent).ok()?;
        }
        let token = format!("{}-{}", std::process::id(), now_ms());
        let host = retention::current_host_id();
        let start_token = retention::process_start_token(std::process::id());
        // A stale lock from a crashed process is reclaimed; a live one
        // belongs to a live writer and this manager proceeds without it
        // (opening a session must stay possible; the lock is a prune guard,
        // not a mutual-exclusion gate for readers).
        for _ in 0..3 {
            match std::fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .open(&lock_path)
            {
                Ok(mut file) => {
                    use std::io::Write as _;
                    let mut content = format!(
                        "pid={}\ntoken={token}\nstarted={}",
                        std::process::id(),
                        now_ms()
                    );
                    if let Some(host) = &host {
                        content.push_str(&format!("\nhost={host}"));
                    }
                    if let Some(start_token) = start_token {
                        content.push_str(&format!("\nstart={start_token}"));
                    }
                    content.push('\n');
                    let _ = file.write_all(content.as_bytes());
                    return Some(Self {
                        path: lock_path,
                        token,
                        // The first write after acquisition probes the file it
                        // just created; later ones are throttled.
                        probed_at: None,
                    });
                }
                Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {
                    match retention::session_lock_snapshot(&lock_path).state {
                        retention::SessionLockState::Live => {
                            // A dead owner's lock is reclaimable immediately,
                            // even inside the conservative stale-age window:
                            // a normal TUI `/quit` leaves the file behind and
                            // the next `--continue`/resume must not be locked
                            // out for an hour (A27 P0). Live, foreign-host and
                            // unparseable locks stay untouched.
                            if !retention::reclaim_provably_dead_session_lock(&lock_path) {
                                return None;
                            }
                        }
                        retention::SessionLockState::Missing => continue,
                        retention::SessionLockState::Stale => {
                            if !retention::reclaim_stale_session_lock(&lock_path) {
                                // Another reclaimer won or the lock changed:
                                // the next loop iteration re-inspects it.
                                continue;
                            }
                        }
                    }
                }
                Err(_) => return None,
            }
        }
        None
    }

    /// Whether the lock file still exists with this owner's token.
    ///
    /// Probed at most once per `LOCK_REFRESH_INTERVAL`: the file can only stop
    /// naming this owner through an external delete/replace (a live pid is
    /// never reclaimed), and [`Self::reprobe`] re-arms the read after every
    /// failed write, so no append can be attempted against a lock this manager
    /// no longer owns for longer than one cadence.
    fn still_owned(&mut self) -> bool {
        if self
            .probed_at
            .is_some_and(|probed| probed.elapsed() < LOCK_REFRESH_INTERVAL)
        {
            return true;
        }
        self.probed_at = Some(std::time::Instant::now());
        std::fs::read_to_string(&self.path)
            .is_ok_and(|content| content.contains(&format!("token={}", self.token)))
    }

    /// Re-arm the throttled ownership probe ([`Self::still_owned`]) so the
    /// next write re-reads the lock file instead of trusting an answer from
    /// before a failed write.
    fn reprobe(&mut self) {
        self.probed_at = None;
    }

    /// Refresh the lock mtime after a successful append/rewrite. The pid probe
    /// is the primary liveness signal; touching the lock keeps its age young
    /// as a second layer and keeps diagnostics honest. Best-effort: a failed
    /// touch must not fail the transcript write.
    ///
    /// Throttled to `LOCK_REFRESH_INTERVAL` through the file's own mtime: one
    /// `stat` decides whether the open+verify+`set_times` below is due, so a
    /// lock older than the cadence is refreshed immediately while
    /// back-to-back appended rows no longer rewrite it.
    fn touch(&self) {
        if let Ok(metadata) = std::fs::symlink_metadata(&self.path) {
            let young = metadata
                .modified()
                .ok()
                .and_then(|modified| SystemTime::now().duration_since(modified).ok())
                .is_some_and(|age| age < LOCK_REFRESH_INTERVAL);
            if young {
                return;
            }
        }
        let Ok(file) = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .open(&self.path)
        else {
            return;
        };
        // Read and touch through the same handle: a lock replaced between the
        // two operations must not have its mtime refreshed by this owner.
        let mut content = String::new();
        if std::io::Read::read_to_string(&mut &file, &mut content).is_err()
            || !content.contains(&format!("token={}", self.token))
        {
            return;
        }
        let _ = file.set_times(std::fs::FileTimes::new().set_modified(SystemTime::now()));
    }
}

impl Drop for SessionWriterLock {
    fn drop(&mut self) {
        // Never delete a lock a different process has since acquired (stale
        // cleanup + recreate race): only the owner's token may remove it.
        if let Ok(content) = std::fs::read_to_string(&self.path) {
            if content.contains(&format!("token={}", self.token)) {
                let _ = std::fs::remove_file(&self.path);
            }
        }
    }
}

/// Process-global sequence for [`SessionManager::storage_generation`]
/// (PIR-BIN-105/108): unique across manager instances, so a fresh manager
/// opened over the same path can never collide with an outgoing instance's
/// cached generation.
static STORAGE_GENERATION_SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);

fn next_storage_generation() -> u64 {
    STORAGE_GENERATION_SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
}

/// Manages one conversation session as an append-only entry tree stored in a
/// JSONL file (the pir facade over upstream `SessionManager` semantics).
#[derive(Debug)]
pub struct SessionManager {
    session_id: String,
    /// Planned/actual session file path (`None` when not persisting).
    session_file: Option<PathBuf>,
    session_dir: PathBuf,
    /// The caller-supplied directory when it is NOT the cwd's default one
    /// (upstream `customSessionDir`). `None` means this manager stores in the
    /// default per-cwd directory, which is the fact `list`'s cwd filter and
    /// `continueRecent` branch on.
    custom_session_dir: Option<PathBuf>,
    cwd: String,
    persist: bool,
    /// Advisory `.<name>.lock` held while this manager may append; removed on
    /// `Drop`. `None` when not persisting or when another process holds it.
    writer_lock: Option<SessionWriterLock>,
    /// Exclusive claim on an explicit session id (`--session-id`) held from
    /// [`SessionManager::create_with_id`] until the first transcript write
    /// materializes the file. Released on `Drop`/branch/new-session too.
    create_lock: Option<SessionWriterLock>,
    /// Whether the file exists and future appends go through the fast path.
    flushed: bool,
    /// Reused append handle for `session_file` (opened lazily once the file
    /// exists). Every append still writes the line through to the OS, so a
    /// fresh open sees each completed line immediately; only the `sync_all`
    /// durability barrier is deferred (see [`SessionManager::sync_now`] and
    /// the `Drop` impl). Cleared whenever the path or the file contents are
    /// replaced ([`SessionManager::rewrite_file`],
    /// [`SessionManager::set_session_file`], a new/branched session) so a
    /// stale descriptor can never append to an unlinked or superseded file.
    append_file: Option<std::fs::File>,
    /// Length of `session_file` as written through [`Self::append_file`].
    /// A path whose length no longer matches was deleted, truncated or
    /// replaced behind the handle; the handle is then dropped and reopened
    /// by path (a deleted path fails exactly like the old per-append open),
    /// so an append can never vanish into an unlinked inode.
    append_len: u64,
    /// Filesystem identity of the file `append_file` refers to. The length
    /// alone cannot tell an atomic rewrite (same-directory temp + rename)
    /// from an ordinary append: when the replacement has the same length the
    /// stale handle would keep writing the superseded inode and the entry
    /// would silently vanish. Compared against the identity at `session_file`
    /// before every append ([`Self::append_handle_matches_path`]). `None`
    /// means the platform/filesystem exposes no identity; the handle is then
    /// reopened by path for every append.
    append_identity: Option<crate::file_identity::FileIdentity>,
    /// Every parsed line, header first (upstream `fileEntries`). Entries are
    /// `Arc`-shared with the `by_id` index so each parsed entry is held once
    /// in memory instead of twice (the index clone used to deep-copy every
    /// message, including full tool-result file contents, on every load and
    /// append).
    file_entries: Vec<Arc<FileEntry>>,
    /// Raw text of lines that failed to deserialize on load. Their presence
    /// refuses migration rewrites so the file is never erased mid-entry.
    unparsed_raw_lines: Vec<String>,
    by_id: HashMap<String, Arc<FileEntry>>,
    /// Resident position of each id in `file_entries`, maintained in lockstep
    /// with `by_id` (`build_index` / `append_entry` / `new_session`). The
    /// per-prompt leaf→root walks resolve the parent chain through this one
    /// map instead of rebuilding an id index 4-6 times per prompt
    /// ([`projection::EntryPositions`]).
    entry_positions: HashMap<String, usize>,
    /// Bumped by every [`Self::build_index`] — i.e. whenever the resident list
    /// is REBUILT from storage (load/replace, `set_session_file`, widen,
    /// live-trim, branched session). Consumer caches whose key is otherwise
    /// only the storage IDENTITY (session id + path + count + leaf) include
    /// this so a same-path reload of an externally EDITED file invalidates
    /// them: ids survive an edit, bytes do not (PIR-BIN-105, R7's branch text).
    ///
    /// Values come from a PROCESS-GLOBAL sequence, not a per-instance counter:
    /// a fresh manager opened over the same path (a same-path
    /// `ctx.switchSession`) must never collide with the outgoing instance's
    /// generation, or a cached splice could survive the swap (PIR-BIN-108).
    storage_generation: u64,
    /// Interned `toolsAdded` payloads shared by every compaction checkpoint.
    /// The loadout is identical across hundreds of compactions; storing one
    /// `Arc` per distinct schema instead of a deep `serde_json::Value` per
    /// checkpoint keeps long compaction-heavy sessions bounded.
    tool_schema_intern: HashMap<String, Arc<JsonValue>>,
    /// Latest label per target id, indexed by `build_index` from the
    /// resident `file_entries` only: on a paged manager a label change in the
    /// skipped prefix is absent here (see [`SessionManager::get_label`]).
    labels_by_id: BTreeMap<String, String>,
    label_timestamps_by_id: BTreeMap<String, String>,
    leaf_id: Option<String>,
    /// Injected failure for the NEXT append (test seam; always `None` in
    /// production).
    append_failure: Option<AppendFailure>,
    /// How many appends to let pass before `append_failure` fires (test seam;
    /// `0` fails the next one). Lets a test target the SECOND append of a
    /// multi-append sequence, which is what `append_startup_state` needs.
    append_failure_after: usize,
    /// Keep failing every append once `append_failure` has fired, instead of
    /// consuming the seam on the first failure (test seam; always `false` in
    /// production). The per-message sink and the post-run batch are two
    /// different writers, so a test proving the BATCH path needs both to fail.
    append_failure_persistent: bool,
    /// Restrict the armed failure to tool-result message rows (test seam; the
    /// only production value is "no filter"). A real transient failure can hit
    /// one writer's row while the recovery omission's `context_edit` rows still
    /// land, which is the shape `a_failed_post_run_batch` needs.
    append_failure_only_tool_results: bool,
    /// Injected stall for the NEXT append (test/profiling seam; always `None`
    /// in production). Executed where the file write happens, so an off-thread
    /// append proves the async runtime is not blocked.
    append_stall: Option<std::time::Duration>,
    /// Injected stall for the NEXT diagnostic compaction-trigger WIDEN (test
    /// seam; always `None` in production). Executed where the blocking widen
    /// runs, so callers can prove the async runtime is not blocked.
    widen_stall: Option<std::time::Duration>,
    /// Number of full projections this manager has built (test/profiling
    /// probe for "one projection per prompt": a prompt must not build the
    /// transcript twice when no compaction runs).
    projection_builds: AtomicU64,
    /// PAGED mode (pir extension): the entries before the tail window stayed on
    /// disk and are NOT resident. See [`SessionManager::open_paged`].
    paged: Option<PagedWindow>,
    /// LIVE-TAIL mode (pir extension, PIR-SDK-018): a durable session this
    /// process writes may keep only a bounded resident tail between prompts.
    /// Configured by the SDK builder; `trim_resident_tail` arms the same
    /// `PagedWindow` machinery `open_paged` uses, and the next prompt widens
    /// from the append-only file before building its context.
    live_tail_trim: Option<(usize, usize)>,
    /// Whether `paged` was armed by `trim_resident_tail` (not `open_paged`).
    /// Whole-transcript read paths widen such a manager on demand; a
    /// user-opened paged session keeps its tail window.
    live_trimmed: bool,
    /// PIR-SDK-024: the newest compaction entry pinned into the resident list
    /// by [`Self::trim_resident_tail`] even though its bytes lie before the
    /// tail window's `page_start` (the checkpoint must stay in the model
    /// context while its summarized prefix is trimmed). Prefix streamers skip
    /// this id so `for_each_prefix_entry` + the resident list still cover the
    /// file exactly once.
    resident_anchor_id: Option<String>,
    /// Bounded LRU of parsed prefix pages plus its background-prefetch
    /// bookkeeping. Created by [`SessionManager::open_paged`]; `None` for a
    /// full/in-memory manager (nothing is ever read back from disk).
    #[cfg(feature = "session")]
    page_cache: Option<Arc<page_cache::PageCache>>,
}

/// The paged-open state of a [`SessionManager`]: the byte window that is NOT
/// resident. Every API that would need the prefix either streams it
/// ([`SessionManager::for_each_prefix_entry`]) or refuses the operation
/// ([`SessionManager::rewrite_file`]), so a tail window can never be written
/// back as if it were the whole session.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PagedWindow {
    /// Byte offset where the resident tail window starts.
    pub page_start: u64,
    /// File length at the time of the paged open.
    pub file_bytes: u64,
    /// Entries before the resident window (from the page's parse counters).
    pub parsed_entries: usize,
}

/// Options for [`SessionManager::new_session`] (upstream `NewSessionOptions`).
#[derive(Debug, Clone, Default)]
pub struct NewSessionOptions {
    pub id: Option<String>,
    pub parent_session: Option<String>,
}

/// A persisted session whose header `cwd` no longer exists (upstream
/// `SessionCwdIssue`, session-cwd.ts:3-7).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MissingSessionCwd {
    pub session_file: PathBuf,
    pub session_cwd: String,
}

impl MissingSessionCwd {
    /// Upstream `formatMissingSessionCwdError` (session-cwd.ts:35-38).
    pub fn error_message(&self, fallback_cwd: &str) -> String {
        format!(
            "Stored session working directory does not exist: {}\nSession file: {}\nCurrent working directory: {}",
            self.session_cwd,
            self.session_file.display(),
            fallback_cwd
        )
    }
}

/// Named inputs for [`SessionManager::append_compaction_off_thread`].
pub struct CompactionAppendArgs {
    /// Summary text stored on the compaction entry.
    pub summary: String,
    /// Entry id of the first kept entry; `None` self-retains the entry.
    pub first_kept_entry_id: Option<String>,
    /// Projected token count before the cut.
    pub tokens_before: u64,
    /// Upstream `details` payload (file ops, etc.).
    pub details: Option<JsonValue>,
    /// Usage of the summarizer call that produced the summary.
    pub usage: Option<Usage>,
    /// Whether the compaction was generated by an extension hook.
    pub from_hook: bool,
}

/// Named inputs for [`SessionManager::append_bash_execution`].
pub struct BashExecutionRecord<'a> {
    /// Command line that produced the output.
    pub command: &'a str,
    /// Captured command output.
    pub output: &'a str,
    /// Process exit code; `None` when the command did not complete.
    pub exit_code: Option<i64>,
    /// Whether the command was cancelled.
    pub cancelled: bool,
    /// Whether the captured output was truncated.
    pub truncated: bool,
    /// Path to the full output when it was spilled to disk.
    pub full_output_path: Option<&'a str>,
    /// Why the full-output file could not be written, when truncation lost
    /// output (upstream `BashExecutionMessage.fullOutputError`).
    pub full_output_error: Option<&'a str>,
    /// Whether the record is hidden from the model context.
    pub exclude_from_context: bool,
    /// Wall-clock timestamp in milliseconds.
    pub timestamp: u64,
}

impl SessionManager {
    fn new(
        cwd: &str,
        session_dir: &Path,
        session_file: Option<PathBuf>,
        persist: bool,
        new_session_options: Option<NewSessionOptions>,
        preloaded_file_entries: Option<Vec<FileEntry>>,
    ) -> crate::Result<Self> {
        // `session` feature OFF: this build has no JSONL reader/writer. Every
        // file-backed constructor funnels through here, so this is the ONE
        // degradation seam: asking for a file fails with the typed notice, and
        // asking for a session (persist == false, or `create`, which the
        // feature-off twins below route here) gets a fully working in-memory
        // manager whose `session_file()` is `None`.
        #[cfg(not(feature = "session"))]
        {
            // No JSONL reader exists in this build, so a preloaded entry list
            // has no consumer; keep the parameter for the shared constructor
            // signature without a dead-code/unused-variable warning.
            let _ = preloaded_file_entries;
            if session_file.is_some() || persist {
                if session_file.is_some() {
                    return Err(anyhow::anyhow!(SESSION_PERSISTENCE_DISABLED));
                }
                tracing::warn!("{SESSION_PERSISTENCE_DISABLED}");
            }
            Self::new_in_memory_only(cwd, session_dir, new_session_options)
        }
        #[cfg(feature = "session")]
        {
            Self::new_with_persistence(
                cwd,
                session_dir,
                session_file,
                persist,
                new_session_options,
                preloaded_file_entries,
            )
        }
    }

    /// Build a working, never-persisted manager (the `session`-feature-off
    /// shape of every constructor). Kept separate so the enabling path above is
    /// byte-identical to the pre-gate code.
    #[cfg(not(feature = "session"))]
    fn new_in_memory_only(
        cwd: &str,
        session_dir: &Path,
        new_session_options: Option<NewSessionOptions>,
    ) -> crate::Result<Self> {
        let mut manager = Self {
            session_id: String::new(),
            session_file: None,
            // Upstream's constructor classifies the requested directory here:
            // the cwd's own default counts as default storage, so asking for
            // it explicitly must NOT mark a custom directory.
            custom_session_dir: custom_session_dir_of(&resolve_path_str(cwd), session_dir),
            session_dir: session_dir.to_path_buf(),
            cwd: resolve_path_str(cwd),
            persist: false,
            writer_lock: None,
            create_lock: None,
            flushed: false,
            append_file: None,
            append_len: 0,
            append_identity: None,
            file_entries: Vec::new(),
            unparsed_raw_lines: Vec::new(),
            by_id: HashMap::new(),
            entry_positions: HashMap::new(),
            storage_generation: next_storage_generation(),
            tool_schema_intern: HashMap::new(),
            labels_by_id: BTreeMap::new(),
            label_timestamps_by_id: BTreeMap::new(),
            leaf_id: None,
            append_failure: None,
            append_failure_after: 0,
            append_failure_persistent: false,
            append_failure_only_tool_results: false,
            append_stall: None,
            widen_stall: None,
            projection_builds: AtomicU64::new(0),
            paged: None,
            live_tail_trim: None,
            live_trimmed: false,
            resident_anchor_id: None,
        };
        manager.new_session(new_session_options)?;
        Ok(manager)
    }

    #[cfg(feature = "session")]
    fn new_with_persistence(
        cwd: &str,
        session_dir: &Path,
        session_file: Option<PathBuf>,
        persist: bool,
        new_session_options: Option<NewSessionOptions>,
        preloaded_file_entries: Option<Vec<FileEntry>>,
    ) -> crate::Result<Self> {
        let cwd = resolve_path_str(cwd);
        // v1.8.0: the directory is created LAZILY, when the first session file
        // is written, instead of eagerly in the constructor — a manager that
        // never persists (or a `--help`-style run that builds one and exits)
        // must not litter the filesystem.
        let mut manager = Self {
            session_id: String::new(),
            session_file: None,
            custom_session_dir: custom_session_dir_of(&cwd, session_dir),
            session_dir: session_dir.to_path_buf(),
            cwd,
            persist,
            flushed: false,
            writer_lock: None,
            create_lock: None,
            append_file: None,
            append_len: 0,
            append_identity: None,
            file_entries: Vec::new(),
            unparsed_raw_lines: Vec::new(),
            by_id: HashMap::new(),
            entry_positions: HashMap::new(),
            storage_generation: next_storage_generation(),
            tool_schema_intern: HashMap::new(),
            labels_by_id: BTreeMap::new(),
            label_timestamps_by_id: BTreeMap::new(),
            leaf_id: None,
            append_failure: None,
            append_failure_after: 0,
            append_failure_persistent: false,
            append_failure_only_tool_results: false,
            append_stall: None,
            widen_stall: None,
            projection_builds: AtomicU64::new(0),
            paged: None,
            live_tail_trim: None,
            live_trimmed: false,
            resident_anchor_id: None,
            page_cache: None,
        };
        match session_file {
            Some(path) => manager.set_session_file(&path, preloaded_file_entries)?,
            None => match preloaded_file_entries {
                Some(entries) if !entries.is_empty() => {
                    manager.load_entries(entries, new_session_options)?
                }
                _ => {
                    manager.new_session(new_session_options)?;
                }
            },
        }
        Ok(manager)
    }

    /// Re-acquire the writer-presence lock for the current `session_file`.
    /// Releases any previous lock first; best-effort (a fresh foreign lock is
    /// honored, not overwritten).
    ///
    /// A planned-but-not-yet-materialized session has no transcript for
    /// retention to protect, so no lock is created for it here: the first
    /// write ([`Self::persist_entry`]) or rewrite ([`Self::rewrite_file`])
    /// calls [`Self::ensure_writer_lock`] before creating the file. A manager
    /// that only planned a path (the extension host's `SessionManager.create`)
    /// therefore does not leave a live `.<name>.jsonl.lock` next to a session
    /// another process materialized from the same planned path.
    fn refresh_writer_lock(&mut self) {
        self.writer_lock = None;
        if !self.persist {
            return;
        }
        if let Some(path) = self.session_file.clone() {
            if path.exists() {
                self.writer_lock = SessionWriterLock::acquire(&path);
            }
        }
    }

    /// Refuse to attach a second writer to an EXISTING session whose
    /// `.<name>.jsonl.lock` names another live process.
    ///
    /// [`Self::refresh_writer_lock`] deliberately proceeds without the lock
    /// when a live owner exists, so history previews and read-only opens stay
    /// possible. Every host that will append to the session (print, TUI,
    /// RPC, remote attach) must call this after opening: otherwise a second
    /// process silently interleaves its turns into the live transcript
    /// (A28-F01). A lock owned by this same process is allowed: opening the
    /// current session a second time for `/fork`/`/export` is a same-process
    /// read, not another writer.
    ///
    /// A lock whose owner is PROVABLY DEAD never blocks (A27 P0): the caller
    /// reclaims it and takes the guard itself. The open-time attempt in
    /// [`Self::refresh_writer_lock`] can lose a race the open cannot control —
    /// a third-party handle opened without `FILE_SHARE_DELETE` (a scanner,
    /// indexer or reader) makes the unlink fail with a sharing violation, and
    /// the outgoing owner's last `touch()` can land between two inspection
    /// snapshots (PIR-TUI-025). Retrying here is what turns that transient
    /// filesystem condition into a successful resume instead of a refusal
    /// that accuses the dead pid of "still using" the session.
    pub fn ensure_exclusive_writer(&mut self) -> crate::Result<()> {
        if !self.persist {
            return Ok(());
        }
        let Some(path) = self.session_file.clone() else {
            return Ok(());
        };
        if !path.exists() || self.writer_lock.is_some() {
            return Ok(());
        }
        let Some(lock_path) = retention::session_lock_path(&path) else {
            // No sidecar path can be derived (non-UTF-8 session file name):
            // there is nothing another writer could be holding.
            return Ok(());
        };
        // Bounded retry on the DEAD-owner path only; a live/foreign/unparseable
        // owner breaks out immediately and falls through to the refusal.
        const RECLAIM_ATTEMPTS: u64 = 4;
        for attempt in 0..RECLAIM_ATTEMPTS {
            if !retention::session_lock_owner_is_provably_dead(&lock_path) {
                break;
            }
            if retention::reclaim_provably_dead_session_lock(&lock_path) {
                if let Some(lock) = SessionWriterLock::acquire(&path) {
                    self.writer_lock = Some(lock);
                    return Ok(());
                }
            }
            if attempt + 1 < RECLAIM_ATTEMPTS {
                // A sharing violation is transient (the holder closes its
                // handle); back off a few ms and re-inspect instead of
                // reporting the dead owner as a competing writer.
                std::thread::sleep(std::time::Duration::from_millis(2 * (attempt + 1)));
            }
        }
        // One last acquisition attempt: a reclaimer may have released the file
        // after the loop's final probe.
        if let Some(lock) = SessionWriterLock::acquire(&path) {
            self.writer_lock = Some(lock);
            return Ok(());
        }
        if !lock_path.exists() {
            // The lock vanished after all (its holder was the dead owner or a
            // reclaimer): nothing blocks this writer.
            return Ok(());
        }
        let owner = retention::session_lock_owner_pid(&lock_path);
        if owner == Some(std::process::id()) {
            return Ok(());
        }
        if retention::session_lock_owner_is_provably_dead(&lock_path) {
            // The owner is gone; the only reason the file is still here is an
            // unrelated process holding it open without delete sharing. Such a
            // file cannot protect a live writer, so it must not refuse this
            // resume. Proceed without the advisory guard: the transcript gets
            // a fresh mtime immediately, which keeps retention's
            // `ACTIVE_WRITE_SAFETY_WINDOW` protection in force.
            tracing::warn!(
                session_id = %self.session_id,
                lock = %lock_path.display(),
                "session lock belongs to a dead process but cannot be reclaimed; \
                 proceeding without the advisory lock"
            );
            return Ok(());
        }
        match owner {
            Some(pid) => anyhow::bail!(
                "Session '{}' is already in use by another process (pid {pid}); \
                 refusing to create a second writer for the same session id",
                self.session_id
            ),
            None => anyhow::bail!(
                "Session '{}' is already in use by another process; \
                 refusing to create a second writer for the same session id",
                self.session_id
            ),
        }
    }

    fn ensure_writer_lock(&mut self) {
        if !self.persist {
            return;
        }
        if let Some(lock) = self.writer_lock.as_mut() {
            if lock.still_owned() {
                return;
            }
            // The lock disappeared or belongs to someone else; drop it (Drop
            // will not delete a foreign lock) and try to acquire again.
            self.writer_lock = None;
        }
        if let Some(path) = self.session_file.clone() {
            self.writer_lock = SessionWriterLock::acquire(&path);
        }
    }

    /// Take the cross-process claim for an explicit session id. Unlike the
    /// per-file writer lock (a prune guard), a live holder here is a hard
    /// error: two managers must never materialize two transcripts for one id.
    fn acquire_create_lock(session_dir: &Path, id: &str) -> crate::Result<SessionWriterLock> {
        let Some(lock_path) = retention::session_id_lock_path(session_dir, id) else {
            anyhow::bail!("invalid session id '{id}'");
        };
        if let Some(lock) = SessionWriterLock::acquire_at(lock_path.clone()) {
            return Ok(lock);
        }
        match retention::session_lock_owner_pid(&lock_path) {
            Some(pid) => anyhow::bail!(
                "Session '{id}' is already in use by another process (pid {pid}); \
                 refusing to create a second writer for the same session id"
            ),
            None => anyhow::bail!(
                "Session '{id}' is already in use by another process; \
                 refusing to create a second writer for the same session id"
            ),
        }
    }

    /// Refresh the lock mtime after a successful append/rewrite (throttled to
    /// `LOCK_REFRESH_INTERVAL`; see [`SessionWriterLock::touch`]).
    fn touch_writer_lock(&self) {
        if let Some(lock) = &self.writer_lock {
            lock.touch();
        }
    }

    /// Re-arm the writer lock's throttled ownership probe after a failed
    /// write: the next attempt re-reads the lock file instead of trusting an
    /// answer cached before the failure.
    fn reprobe_writer_lock(&mut self) {
        if let Some(lock) = self.writer_lock.as_mut() {
            lock.reprobe();
        }
    }

    /// Switch to a different session file (used for resume and branching).
    pub fn set_session_file(
        &mut self,
        path: &Path,
        preloaded: Option<Vec<FileEntry>>,
    ) -> crate::Result<()> {
        // Any cached append handle belongs to the previous file.
        self.clear_append_handle();
        // Switching to an explicit path abandons any pending id-creation
        // claim; the path itself is the rendezvous from here on.
        self.create_lock = None;
        // Parsed prefix pages are keyed by path, but a manager switching files
        // has no use for the outgoing session's cache; dropping it returns the
        // memory immediately.
        #[cfg(feature = "session")]
        {
            self.page_cache = None;
        }
        // M26: the tail-window state describes the OLD file. Leaving it set
        // after a switch kept a fully loaded replacement "paged": whole-file
        // rewrites were refused, `has_system_message` answered from the stale
        // skip flag, and the next prompt tried to widen a window that no
        // longer names anything. Every armed tail window belongs to the
        // outgoing transcript.
        self.paged = None;
        self.live_trimmed = false;
        self.resident_anchor_id = None;
        self.session_file = Some(path.to_path_buf());
        self.refresh_writer_lock();
        if path.exists() {
            let entries = match preloaded {
                Some(entries) => {
                    // Preloaded entries carry no unparsed raw lines of their own.
                    self.unparsed_raw_lines.clear();
                    entries.into_iter().map(Arc::new).collect()
                }
                None => {
                    let mut loaded = load_entries_retrying_transient_empties(path)?;
                    // The raw undeserializable lines move out (no clone); the
                    // parse result is consumed right below.
                    self.unparsed_raw_lines = std::mem::take(&mut loaded.unparsed_lines);
                    if !self.unparsed_raw_lines.is_empty() {
                        tracing::warn!(
                            "session {} contains {} undeserializable line(s); \
                             migration rewrites are refused to preserve them",
                            path.display(),
                            self.unparsed_raw_lines.len()
                        );
                    }
                    loaded.into_shared_entries()
                }
            };
            if entries.is_empty() {
                // Empty file: initialize with a valid header. A non-empty file
                // that did not parse must fail without modifying it.
                if std::fs::metadata(path)?.len() > 0 {
                    anyhow::bail!("Session file is not a valid pi session: {}", path.display());
                }
                self.unparsed_raw_lines.clear();
                self.new_session(None)?;
                self.session_file = Some(path.to_path_buf());
                self.refresh_writer_lock();
                self.rewrite_file()?;
                self.flushed = true;
                return Ok(());
            }
            self.load_shared_entries(entries, None)?;
            self.flushed = true;
        } else {
            self.unparsed_raw_lines.clear();
            self.new_session(None)?;
            // Preserve the explicit path (the `--session` flag).
            self.session_file = Some(path.to_path_buf());
            self.refresh_writer_lock();
        }
        Ok(())
    }

    /// Reset to a fresh session (upstream `newSession`): new header, empty
    /// tree, planned file name; nothing is written yet.
    pub fn new_session(
        &mut self,
        options: Option<NewSessionOptions>,
    ) -> crate::Result<Option<PathBuf>> {
        let options = options.unwrap_or_default();
        if let Some(id) = &options.id {
            assert_valid_session_id(id)?;
        }
        let session_id = options.id.clone().unwrap_or_else(new_session_id);
        if self.session_id != session_id {
            // Switching away from an explicit id abandons its creation claim
            // (the old transcript, if any, remains addressable by its file).
            self.create_lock = None;
        }
        self.session_id = session_id;
        let timestamp = iso_from_ms(now_ms());
        let header =
            SessionHeader::new(self.session_id.clone(), self.cwd.clone(), timestamp.clone())
                .with_parent(options.parent_session.clone());
        self.file_entries = vec![Arc::new(FileEntry::Session(header))];
        self.unparsed_raw_lines.clear();
        self.by_id.clear();
        self.entry_positions.clear();
        self.tool_schema_intern.clear();
        self.labels_by_id.clear();
        self.label_timestamps_by_id.clear();
        self.leaf_id = None;
        self.flushed = false;
        // The new session has no file yet (and may reuse the old path).
        self.clear_append_handle();
        // A fresh transcript is complete in memory; drop any tail-window
        // state inherited from the outgoing session.
        self.paged = None;
        self.live_trimmed = false;
        self.resident_anchor_id = None;
        #[cfg(feature = "session")]
        {
            self.page_cache = None;
        }

        if self.persist {
            let file_timestamp = timestamp.replace([':', '.'], "-");
            let path = self
                .session_dir
                .join(format!("{file_timestamp}_{}.jsonl", self.session_id));
            self.session_file = Some(path);
        }
        self.refresh_writer_lock();
        Ok(self.session_file.clone())
    }

    fn load_entries(
        &mut self,
        entries: Vec<FileEntry>,
        options: Option<NewSessionOptions>,
    ) -> crate::Result<()> {
        let entries: Vec<Arc<FileEntry>> = entries.into_iter().map(Arc::new).collect();
        self.load_shared_entries(entries, options)
    }

    /// [`Self::load_entries`] over ALREADY SHARED entries: the paged open
    /// hands over the tail page's own `Arc<FileEntry>` handles, so loading a
    /// resident window never deep-clones every stored tool result just to
    /// wrap the copies in new `Arc`s. Only compaction entries need mutable
    /// access (for `toolsAdded` interning); `Arc::make_mut` clones at most
    /// that one entry, never the transcript.
    fn load_shared_entries(
        &mut self,
        mut entries: Vec<Arc<FileEntry>>,
        options: Option<NewSessionOptions>,
    ) -> crate::Result<()> {
        // Upstream `_loadEntries` searches the WHOLE list for the session
        // header (`entries.find((e) => e.type === "session")`), not just the
        // first entry.
        let header = entries.iter().find_map(|entry| entry.as_header()).cloned();
        // A full entry list is authoritative: any pinned compaction anchor
        // belongs to a previous (trimmed) window.
        self.resident_anchor_id = None;
        match header {
            Some(header) => {
                self.session_id = header.id.clone();
                // Upstream `open` adopts the session header cwd.
                self.cwd = resolve_path_str(&header.cwd);
                self.tool_schema_intern.clear();
                for entry in &mut entries {
                    if matches!(entry.as_ref(), FileEntry::Compaction(_)) {
                        self.intern_compaction_tools(Arc::make_mut(entry));
                    }
                }
                self.file_entries = entries;
                if self.migrate_to_current_version() {
                    // Never erase undeserializable lines: refuse the rewrite
                    // when the file carried any (upstream keeps unknown data;
                    // a rewrite from the parsed subset would drop it).
                    if self.unparsed_raw_lines.is_empty() {
                        self.rewrite_file()?;
                    } else {
                        tracing::warn!(
                            "session {} holds undeserializable lines; migration \
                             applied in memory but the file was NOT rewritten",
                            self.session_file
                                .as_deref()
                                .map(Path::display)
                                .unwrap_or_else(|| Path::new("?").display())
                        );
                    }
                }
            }
            None => {
                self.new_session(options)?;
                for entry in &mut entries {
                    if matches!(entry.as_ref(), FileEntry::Compaction(_)) {
                        self.intern_compaction_tools(Arc::make_mut(entry));
                    }
                }
                self.file_entries.extend(entries);
            }
        }
        self.build_index();
        Ok(())
    }

    /// Migrate v1/v2 sessions in place (upstream `migrateToCurrentVersion`).
    /// v1 → v2 adds the id/parentId tree (ids and linear parent chaining are
    /// assigned ONLY where missing, upstream `migrateV1ToV2`) and converts
    /// compaction `firstKeptEntryIndex` to `firstKeptEntryId`; v2 → v3 ONLY
    /// bumps the header version and renames the `hookMessage` message role to
    /// `custom` (the rename itself happens at parse time in
    /// `load_entries_from_file` so the migrated messages deserialize; upstream
    /// `migrateV2ToV3`) — a v2 file's id/parentId branch structure is
    /// preserved untouched.
    fn migrate_to_current_version(&mut self) -> bool {
        let version = self
            .file_entries
            .iter()
            .find(|entry| entry.is_header())
            .and_then(|entry| entry.as_header())
            .and_then(|header| header.version)
            .unwrap_or(1);
        if version >= CURRENT_SESSION_VERSION {
            return false;
        }
        if version < 2 {
            // v1 → v2 (upstream `migrateV1ToV2`): entries carry no ids, so
            // assign them and chain the linear parent tree; the chaining is
            // skipped for any entry that already has an id so an existing
            // structure is never re-linked.
            let mut used_ids: std::collections::HashSet<String> = self
                .file_entries
                .iter()
                .filter_map(|entry| entry.id())
                .filter(|id| !id.is_empty())
                .map(str::to_owned)
                .collect();
            let mut previous_id: Option<String> = None;
            for entry in &mut self.file_entries {
                // Only the migration path mutates stored entries; `make_mut`
                // clones (at most) the single entry being migrated.
                match Arc::make_mut(entry) {
                    FileEntry::Session(header) => header.version = Some(CURRENT_SESSION_VERSION),
                    FileEntry::Message(MessageEntry { id, parent_id, .. })
                    | FileEntry::ThinkingLevelChange(ThinkingLevelChangeEntry {
                        id,
                        parent_id,
                        ..
                    })
                    | FileEntry::ModelChange(ModelChangeEntry { id, parent_id, .. })
                    | FileEntry::Usage(UsageEntry { id, parent_id, .. })
                    | FileEntry::Compaction(CompactionEntry { id, parent_id, .. })
                    | FileEntry::BranchSummary(BranchSummaryEntry { id, parent_id, .. })
                    | FileEntry::Custom(CustomEntry { id, parent_id, .. })
                    | FileEntry::CustomMessage(CustomMessageEntry { id, parent_id, .. })
                    | FileEntry::ContextEdit(ContextEditEntry { id, parent_id, .. })
                    | FileEntry::Label(LabelEntry { id, parent_id, .. })
                    | FileEntry::SessionInfo(SessionInfoEntry { id, parent_id, .. }) => {
                        if id.is_empty() {
                            let new_id = loop {
                                let candidate = new_entry_id();
                                if !used_ids.contains(&candidate) {
                                    break candidate;
                                }
                            };
                            used_ids.insert(new_id.clone());
                            *id = new_id;
                            *parent_id = previous_id.clone();
                        }
                        previous_id = Some(id.clone());
                    }
                }
            }
            // Convert compaction firstKeptEntryIndex → firstKeptEntryId.
            let entry_ids: Vec<Option<String>> = self
                .file_entries
                .iter()
                .map(|entry| entry.id().map(str::to_owned))
                .collect();
            for entry in &mut self.file_entries {
                if let FileEntry::Compaction(compaction) = Arc::make_mut(entry) {
                    if let Some(first_kept_index) = compaction.first_kept_entry_index.take() {
                        if let Some(Some(target)) = entry_ids.get(first_kept_index as usize) {
                            compaction.first_kept_entry_id = target.clone();
                        }
                    }
                }
            }
        }
        // v2 → v3 (and the v1 → v3 header bump): only the version changes.
        // The `hookMessage` → `custom` role rename happens at parse time; no
        // id/parentId mutation, so a v2 branch tree survives the migration.
        for entry in &mut self.file_entries {
            if let FileEntry::Session(header) = Arc::make_mut(entry) {
                header.version = Some(CURRENT_SESSION_VERSION);
            }
        }
        true
    }

    fn build_index(&mut self) {
        // Every call replaces the whole resident list from storage (load/
        // replace, widen, live-trim, branched session): take a fresh
        // process-unique generation so identity-keyed consumer caches (R7's
        // branch text) refuse a splice over a same-path reload of an
        // externally edited file (PIR-BIN-105) — and can never collide with
        // another manager instance over the same path (PIR-BIN-108).
        self.storage_generation = next_storage_generation();
        self.by_id.clear();
        self.entry_positions.clear();
        // Exact capacity: the index has one slot per non-header resident
        // entry. A `BTreeMap` node per 11 entries plus per-key String clones
        // was measurable on a full widen; `HashMap` with the exact entry count
        // allocates one table and keeps the same O(1) lookups (no caller
        // iterates `by_id` in order).
        self.by_id.reserve(self.file_entries.len());
        self.entry_positions.reserve(self.file_entries.len());
        self.labels_by_id.clear();
        self.label_timestamps_by_id.clear();
        self.leaf_id = None;
        for (position, entry) in self.file_entries.iter().enumerate() {
            if entry.is_header() {
                continue;
            }
            let id = entry.entry_id().to_owned();
            self.by_id.insert(id.clone(), entry.clone());
            self.entry_positions.insert(id.clone(), position);
            self.leaf_id = Some(id);
            if let FileEntry::Label(label) = entry.as_ref() {
                let target = label.target_id.clone();
                // An empty label clears like a missing one (upstream `if (label)`).
                match label.label.as_deref().filter(|text| !text.is_empty()) {
                    Some(text) => {
                        self.labels_by_id.insert(target.clone(), text.to_owned());
                        self.label_timestamps_by_id
                            .insert(target, label.timestamp.clone());
                    }
                    None => {
                        self.labels_by_id.remove(&target);
                        self.label_timestamps_by_id.remove(&target);
                    }
                }
            }
        }
    }

    /// Refuse a whole-file rewrite on a paged manager BEFORE the caller
    /// mutates anything.
    ///
    /// Never write a tail window back as if it were the whole session: a
    /// rewrite (migration, branch-to-new-file) would silently drop the unread
    /// prefix. Callers that need a rewrite widen first (`widen_to_full`).
    /// APPEND paths are unaffected. This is shared by [`Self::rewrite_file`]
    /// and [`Self::create_branched_session`] so both refuse with the same
    /// honest error — the branch path must bail at its TOP, because by the
    /// time its final `rewrite_file` runs it has already replaced the
    /// entries/id/path with a truncated transcript.
    fn reject_paged_rewrite(&self) -> crate::Result<()> {
        if self.paged.is_some() {
            anyhow::bail!(
                "session {} is open as a tail page; reopen it fully before rewriting",
                self.session_file
                    .as_deref()
                    .map(Path::display)
                    .unwrap_or_else(|| Path::new("?").display())
            );
        }
        Ok(())
    }

    fn rewrite_file(&mut self) -> crate::Result<()> {
        // The rewrite replaces the file, so any cached append handle would
        // point at the superseded file and silently drop later appends: drop
        // it first. The next append reopens lazily.
        self.clear_append_handle();
        self.reject_paged_rewrite()?;
        if !self.persist {
            return Ok(());
        }
        let Some(path) = self.session_file.clone() else {
            return Ok(());
        };
        // A rewrite can materialize a planned session (branch-to-new-file) or
        // replace an existing one. Take the writer-presence lock before the
        // file exists so retention can never observe the new transcript
        // unguarded.
        self.ensure_writer_lock();
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        let mut content = String::new();
        for entry in &self.file_entries {
            content.push_str(&serde_json::to_string(entry)?);
            content.push('\n');
        }
        // Atomic rewrite: write the full content to a same-directory temp
        // file, flush + fsync it, then rename it over the session file. A
        // crash mid-write can no longer corrupt the live session file — the
        // worst case is a leftover temp file.
        //
        // The temp name is UNIQUE per rewrite (pid + a process-local counter):
        // two writers rewriting the same session path must never share one
        // temp file, or their contents would interleave before the rename and
        // the last rename would publish a mixture of both transcripts.
        //
        // ORDERING / DURABILITY INVARIANT: the published path only ever names
        // a file whose bytes are complete and flushed. (1) the whole
        // transcript is written to the temp file and `sync_all`ed BEFORE the
        // rename, so no reader and no crash can observe a short transcript
        // under the live name; (2) the rename is one atomic
        // `MoveFileExW(MOVEFILE_REPLACE_EXISTING)` / `rename(2)`, so the live
        // path never passes through a missing or zero-length state (the old
        // `remove_file` + rename fallback did); (3) the parent directory is
        // synced afterwards on Unix, where a rename is only durable once the
        // directory entry is. The live path is never truncated or removed
        // first, and `create_new` on the temp means a recycled pid can never
        // inherit a stale crashed writer's bytes.
        let (mut file, tmp_path) = create_new_rewrite_temp(&path)?;
        let write_result: crate::Result<()> = (|| {
            file.write_all(content.as_bytes())?;
            file.flush()?;
            file.sync_all()?;
            Ok(())
        })();
        // The handle must be closed before the rename: Windows cannot rename a
        // file whose handle is still open without delete sharing.
        drop(file);
        let write_result = write_result.and_then(|()| {
            // `std::fs::rename` replaces an existing destination atomically on
            // Unix and on Windows (the standard library maps it to
            // `MoveFileExW(MOVEFILE_REPLACE_EXISTING)`), so ONE call is both
            // atomic and sufficient. The previous `remove_file` fallback was
            // destructive: when the rename failed because another process held
            // the session open, removing the destination first could leave NO
            // session file at all. A failed rename now leaves the live file
            // intact and only the fully-written temp behind.
            std::fs::rename(&tmp_path, &path)?;
            sync_parent_dir(&path);
            Ok(())
        });
        if write_result.is_err() {
            let _ = std::fs::remove_file(&tmp_path);
            // Same as the append path: a failed rewrite re-arms the throttled
            // ownership probe for the next write.
            self.reprobe_writer_lock();
        } else {
            self.touch_writer_lock();
        }
        write_result
    }

    /// Whether the session contains a user or assistant message (upstream
    /// `_hasConversation`): the file is created only once it does, so a
    /// prompt survives a failed first turn.
    fn has_conversation(&self) -> bool {
        self.file_entries
            .iter()
            .any(|entry| entry_is_conversation(entry.as_ref()))
    }

    /// Drop the cached append handle and the identity it was opened with.
    /// The next append reopens `session_file` by path; a path that no longer
    /// exists fails exactly like the old per-append open.
    fn clear_append_handle(&mut self) {
        self.append_file = None;
        self.append_len = 0;
        self.append_identity = None;
    }

    /// [`Self::clear_append_handle`] as a test seam: force the next append
    /// through the reopen path without having to fake an external writer.
    #[doc(hidden)]
    pub fn drop_append_handle_for_test(&mut self) {
        self.clear_append_handle();
    }

    /// Whether the cached append handle still names the CURRENT file at
    /// `path`.
    ///
    /// A cached handle outlives an external delete/truncate/replace. The
    /// length catches delete/truncate, but an atomic [`Self::rewrite_file`]
    /// (or a branched rewrite) publishes a NEW inode; when the replacement
    /// happens to have the same length — a migration that only flips the
    /// header `version` is exactly that — a length-only check would keep
    /// appending to the unlinked old file and lose the entry. Compare the
    /// filesystem identity instead. When either side has no identity (an
    /// unsupported platform/filesystem), report a mismatch so the caller
    /// reopens by path: one extra open per append is the correct price for
    /// never writing a superseded inode.
    fn append_handle_matches_path(&self, path: &Path) -> bool {
        let Some(handle_identity) = self.append_identity else {
            return false;
        };
        let Ok(path_metadata) = std::fs::metadata(path) else {
            return false;
        };
        if path_metadata.len() != self.append_len {
            return false;
        }
        // The Windows probe is attribute-only on purpose: a data-read open of a
        // just-written file is what a filter driver scans (measured ~17 ms vs
        // ~60 us), and the append path runs here on every write.
        match crate::file_identity::identity_at(path) {
            Some(path_identity) => path_identity == handle_identity,
            None => false,
        }
    }

    /// Persist one new entry BEFORE the caller commits it to memory.
    ///
    /// The write is the fallible half of an append; the in-memory index
    /// (`by_id`, `file_entries`, `leaf_id`, the label maps) is committed only
    /// after it succeeds. A failed append therefore cannot leave a phantom
    /// leaf a later append parents against (the reopened file would truncate
    /// history at the missing parent), and a retry cannot duplicate the entry.
    ///
    /// Two modes, matching the file lifecycle:
    ///
    /// - **Creating** (`!flushed`): the whole transcript so far plus `entry`
    ///   is written through a `create_new` handle. A failure removes the
    ///   partially written file (nothing existed under the path before), so
    ///   no malformed line survives and the next conversation append can
    ///   create it afresh.
    /// - **Appending** (`flushed`): only `entry` is written through the
    ///   reusable handle. A failure truncates the file back to its previous
    ///   length, so a short `write_all` never leaves a partial JSONL line.
    fn persist_entry(&mut self, entry: &Arc<FileEntry>) -> crate::Result<()> {
        if !self.persist {
            return Ok(());
        }
        let Some(path) = self.session_file.clone() else {
            return Ok(());
        };
        // A manager that could not take the advisory lock at open time (a
        // foreign writer held it then) retries before its first write, so the
        // file it is about to create/append stays protected.
        self.ensure_writer_lock();
        // Consumed even on the file-creation path so a seam armed before the
        // first conversation append cannot fire on a later unrelated append.
        // The seam may be armed to fire after N appends (a multi-append
        // sequence like `append_startup_state` needs its SECOND append). In
        // persistent mode the armed failure survives its own firing, so every
        // later append keeps failing too.
        let scoped_out = self.append_failure_only_tool_results
            && !matches!(
                entry.as_ref(),
                FileEntry::Message(message)
                    if matches!(
                        message.message.role(),
                        "toolResult" | "tool_result" | "tool-result"
                    )
            );
        let failure = if scoped_out {
            None
        } else if self.append_failure_after > 0 {
            self.append_failure_after -= 1;
            None
        } else if self.append_failure_persistent {
            self.append_failure
        } else {
            self.append_failure.take()
        };
        // Test/profiling seam: sleep where the blocking write happens. The
        // async entry point runs this on the blocking pool, so the runtime
        // stays responsive; a synchronous caller would block its own thread.
        if let Some(stall) = self.append_stall.take() {
            std::thread::sleep(stall);
        }
        if !self.flushed {
            if !self.has_conversation() && !entry_is_conversation(entry.as_ref()) {
                return Ok(());
            }
            if let Some(parent) = path.parent() {
                std::fs::create_dir_all(parent)?;
            }
            // `wx` semantics: fail if the file appeared meanwhile.
            let mut file = std::fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .open(&path)
                .map_err(|error| {
                    anyhow::anyhow!("cannot create session {}: {error}", path.display())
                })?;
            use std::io::Write;
            let mut written = 0u64;
            let write_result: crate::Result<()> = (|| {
                for existing in &self.file_entries {
                    let line = serde_json::to_string(existing)?;
                    // One write per row: see `write_json_line`.
                    write_json_line(&mut file, &line)?;
                    written = written.saturating_add(line.len() as u64 + 1);
                }
                let line = serde_json::to_string(entry)?;
                write_json_line(&mut file, &line)?;
                written = written.saturating_add(line.len() as u64 + 1);
                file.flush()?;
                // The creation barrier stays: this is the one write that may
                // not wait for an explicit sync boundary before the file
                // exists at all (same durability as before).
                file.sync_all()?;
                Ok(())
            })();
            if let Err(error) = write_result {
                // Restore the pre-call state: no file existed (the open used
                // `create_new`), so removing it also discards any partial
                // line a short write left behind.
                drop(file);
                let _ = std::fs::remove_file(&path);
                // The invariant is "any FAILED write reprobes" (k5 found this
                // creation path missing it): re-arm the throttled ownership
                // probe so the next attempt re-reads the token instead of
                // trusting a cached answer.
                self.reprobe_writer_lock();
                return Err(error);
            }
            // Reuse the created descriptor for every later append.
            self.append_len = written;
            self.append_identity = crate::file_identity::identity_of(&file);
            self.append_file = Some(file);
            self.flushed = true;
            // The transcript header is on disk now: later `--session-id`
            // lookups resolve this file, so the creation claim can go.
            self.create_lock = None;
            self.touch_writer_lock();
            return Ok(());
        }
        let line = serde_json::to_string(entry)?;
        // A cached handle outlives an external delete/truncate/replace: drop
        // it unless the path still names the SAME file (identity) with the
        // length written through it. A missing path then fails exactly like
        // the old per-append open did, instead of silently appending to the
        // unlinked inode and losing the entry. Identity — not length alone —
        // is what catches a same-length atomic rewrite.
        if self.append_file.is_some() && !self.append_handle_matches_path(&path) {
            self.clear_append_handle();
        }
        if self.append_file.is_none() {
            // L1: the reopen path is documented as repairing a torn tail (see
            // the failed-append warn above). A crash between a row's bytes and
            // its newline - or a rollback that could not truncate - leaves an
            // unterminated line; appending JSON straight onto it would join
            // two records and make both unreadable on every later load.
            #[cfg(feature = "session")]
            repair_missing_trailing_newline(&path).map_err(|error| {
                anyhow::anyhow!("cannot append to session {}: {error}", path.display())
            })?;
            let opened = std::fs::OpenOptions::new()
                .append(true)
                .open(&path)
                .map_err(|error| {
                    anyhow::anyhow!("cannot append to session {}: {error}", path.display())
                })?;
            let metadata = opened.metadata()?;
            self.append_len = metadata.len();
            self.append_identity = crate::file_identity::identity_of(&opened);
            self.append_file = Some(opened);
        }
        // This is the length the file must return to when the write fails.
        let previous_len = self.append_len;
        let write_result: crate::Result<()> = {
            let Some(file) = self.append_file.as_mut() else {
                return Err(anyhow::anyhow!(
                    "session append handle for {} was not initialized",
                    path.display()
                ));
            };
            use std::io::Write;
            (|| {
                if matches!(failure, Some(AppendFailure::BeforeWrite)) {
                    anyhow::bail!("injected session append failure");
                }
                if let Some(AppendFailure::PartialWrite(bytes)) = failure {
                    // The seam writes only a prefix of the row (never the
                    // newline), reproducing the partial-line failure the
                    // rollback below must erase.
                    let row = json_row(&line);
                    let prefix = bytes.min(line.len());
                    write_json_row(file, &row[..prefix])?;
                    anyhow::bail!("injected session append failure");
                }
                // ONE write for the line AND its newline (the same
                // `write_json_line` the create path uses): `O_APPEND`
                // atomicity is per `write`, so two calls let a concurrent
                // appender slip a whole row between this entry's JSON and its
                // newline.
                write_json_line(file, &line)?;
                // Visibility barrier, not a durability one: `File` has no
                // user-space buffer, so the line is already readable by a
                // fresh open after this (a no-op) flush. Only `sync_all` is
                // deferred to [`Self::sync_now`] / session close, where
                // upstream's `appendFileSync` never fsynced per append at all.
                file.flush()?;
                Ok(())
            })()
        };
        if let Err(error) = write_result {
            // Truncate back to the previous transcript length. The handle is
            // tried first; a handle that cannot truncate falls back to a fresh
            // path handle, so the common failure (a short write) leaves no
            // partial JSONL line behind.
            let truncated = self
                .append_file
                .as_mut()
                .is_some_and(|file| file.set_len(previous_len).is_ok());
            let truncated = truncated
                || std::fs::OpenOptions::new()
                    .write(true)
                    .open(&path)
                    .and_then(|file| file.set_len(previous_len))
                    .is_ok();
            if !truncated {
                // Both rollback paths lost: a partial line may remain and the
                // next append would glue a fresh line onto it. The cached
                // handle is dropped below, and the reopen path repairs a
                // missing trailing newline, so the next append is safe — but
                // the operator must hear about it (never silent corruption).
                tracing::warn!(
                    path = %path.display(),
                    previous_len,
                    %error,
                    "session append failed and the rollback could not truncate the partial line; \
                     the next append will repair the file"
                );
            }
            // Drop the cached handle in every case: a failed `write_all` may
            // have advanced its cursor past the truncation (Windows writes at
            // the handle position), and reopening on the next append also
            // re-reads the real length when truncation itself failed.
            self.append_file = None;
            self.append_len = previous_len;
            self.append_identity = None;
            // A failed write may mean the transcript's world moved (a
            // vanished/unwritable session dir, a lock a peer removed): make
            // the next attempt re-probe the lock file instead of trusting the
            // throttled "still owned" answer from before the failure.
            self.reprobe_writer_lock();
            return Err(error);
        }
        self.append_len = previous_len.saturating_add(line.len() as u64 + 1);
        self.touch_writer_lock();
        Ok(())
    }

    /// Inject a deterministic failure into the next append (test/profiling
    /// seam). The append path persists before committing memory and truncates
    /// a partial line, so both variants must leave the transcript intact.
    #[doc(hidden)]
    pub fn fail_next_append_for_test(&mut self, failure: AppendFailure) {
        self.append_failure = Some(failure);
        self.append_failure_after = 0;
        self.append_failure_persistent = false;
    }

    /// Arm a PERSISTENT append failure (test seam): every append from now on
    /// fails, including the ones the post-run batch performs after the sink's
    /// first failure. Proves the recovery omission still runs when the batch
    /// itself cannot write.
    #[doc(hidden)]
    pub fn fail_appends_from_now_for_test(&mut self, failure: AppendFailure) {
        self.append_failure = Some(failure);
        self.append_failure_after = 0;
        self.append_failure_persistent = true;
    }

    /// [`Self::fail_appends_from_now_for_test`] armed after `skip` successful
    /// appends: the first `skip` writes land and every one after fails. A test
    /// proving "the attempt's assistant was persisted, its result was not, and
    /// the batch could not write it either" needs exactly this window.
    #[doc(hidden)]
    pub fn fail_appends_after_for_test(&mut self, skip: usize, failure: AppendFailure) {
        self.append_failure = Some(failure);
        self.append_failure_after = skip;
        self.append_failure_persistent = true;
        self.append_failure_only_tool_results = false;
    }

    /// Fail every append of a TOOL-RESULT message row from now on (test
    /// seam): the recovery omission's `context_edit` rows still land, which
    /// models the real "one writer's row could not be written" case.
    #[doc(hidden)]
    pub fn fail_tool_result_appends_from_now_for_test(&mut self, failure: AppendFailure) {
        self.append_failure = Some(failure);
        self.append_failure_after = 0;
        self.append_failure_persistent = true;
        self.append_failure_only_tool_results = true;
    }

    /// Arm [`Self::fail_next_append_for_test`] on the append AFTER `skip`
    /// successful ones (test seam): `skip == 0` is the next append, `skip == 1`
    /// the one after it.
    #[doc(hidden)]
    pub fn fail_append_after_for_test(&mut self, skip: usize, failure: AppendFailure) {
        self.append_failure = Some(failure);
        self.append_failure_after = skip;
        self.append_failure_persistent = false;
    }

    /// Inject a deterministic stall into the next append (test/profiling
    /// seam). The sleep runs on whatever thread performs the file write, so
    /// [`Self::append_message_off_thread`] proves the async runtime is free
    /// while the blocking pool is busy.
    #[doc(hidden)]
    pub fn stall_next_append_for_test(&mut self, stall: std::time::Duration) {
        self.append_stall = Some(stall);
    }

    /// Inject a deterministic stall into the next [`Self::widen_to_full`]
    /// (test/profiling seam). The sleep runs on whatever thread performs the
    /// widen, so the paged run-start path can prove the widen runs on the
    /// blocking pool and not on a runtime worker.
    #[doc(hidden)]
    pub fn stall_next_widen_for_test(&mut self, stall: std::time::Duration) {
        self.widen_stall = Some(stall);
    }

    /// Share one `toolsAdded` allocation across all compaction checkpoints
    /// with the same loadout. The JSON stays byte-identical on disk; only the
    /// in-memory representation is interned.
    fn intern_compaction_tools(&mut self, entry: &mut FileEntry) {
        let FileEntry::Compaction(compaction) = entry else {
            return;
        };
        let Some(system) = compaction.system_message.as_mut() else {
            return;
        };
        let Some(tools) = system.tools_added.take() else {
            return;
        };
        let Ok(key) = serde_json::to_string(tools.as_ref()) else {
            system.tools_added = Some(tools);
            return;
        };
        if let Some(existing) = self.tool_schema_intern.get(&key) {
            system.tools_added = Some(Arc::clone(existing));
        } else {
            self.tool_schema_intern.insert(key, Arc::clone(&tools));
            system.tools_added = Some(tools);
        }
    }

    fn append_entry(&mut self, mut entry: FileEntry) -> crate::Result<String> {
        self.intern_compaction_tools(&mut entry);
        let id = entry.entry_id().to_owned();
        let entry = Arc::new(entry);
        // Persist before committing ANY memory state (by_id, file_entries,
        // leaf_id, label maps): on error the transcript keeps its previous
        // leaf and the next append parents correctly against it.
        self.persist_entry(&entry)?;
        if let FileEntry::Label(label) = entry.as_ref() {
            let target = label.target_id.clone();
            // An empty label clears like a missing one (upstream `if (label)`).
            match label.label.as_deref().filter(|text| !text.is_empty()) {
                Some(text) => {
                    self.labels_by_id.insert(target.clone(), text.to_owned());
                    self.label_timestamps_by_id
                        .insert(target, label.timestamp.clone());
                }
                None => {
                    self.labels_by_id.remove(&target);
                    self.label_timestamps_by_id.remove(&target);
                }
            }
        }
        // One allocation per append: the same `Arc` is shared between the
        // index and the entry list instead of deep-copying the whole message
        // (tool results carry full file contents) into `by_id`.
        self.by_id.insert(id.clone(), Arc::clone(&entry));
        self.entry_positions
            .insert(id.clone(), self.file_entries.len());
        self.file_entries.push(entry);
        self.leaf_id = Some(id.clone());
        Ok(id)
    }

    /// Flush the session's reusable append handle and wait for the
    /// durability barrier (`sync_all`).
    ///
    /// Every appended line is already complete and visible to a fresh open
    /// (the file handle has no user-space buffer); this only defers the
    /// fsync, which upstream's `appendFileSync` never paid per append
    /// either. Hosts call this at explicit boundaries — turn end / session
    /// close — instead of paying one fsync per entry. [`Drop`] syncs
    /// best-effort as the session-close boundary.
    pub fn sync_now(&self) -> crate::Result<()> {
        if let Some(file) = &self.append_file {
            file.sync_all()?;
        }
        // The session-close/explicit barrier also brings the writer lock's
        // age up to date (throttled: a lock younger than the cadence is left
        // alone), so a crash right after a sync leaves a lock whose mtime is
        // within one cadence of the last durable write.
        self.touch_writer_lock();
        Ok(())
    }

    // ------------------------------------------------------------------
    // Construction
    // ------------------------------------------------------------------

    /// Create a new session under `session_dir`. The file itself is created
    /// lazily on the first user or assistant message.
    pub fn create(cwd: &str, session_dir: impl AsRef<Path>) -> crate::Result<Self> {
        Self::new(cwd, session_dir.as_ref(), None, true, None, None)
    }

    /// Create a new session file whose id (and file name) is `id` (upstream
    /// `SessionManager.create(cwd, dir, { id })`).
    ///
    /// An explicit id may materialize at most ONE transcript. The file name
    /// embeds a creation timestamp, so the file lookup alone cannot serialize
    /// two processes that both start from an empty session directory: the id
    /// is claimed with an exclusive `.session-<id>.lock` before the manager is
    /// built, and the claim stays held until [`Self::persist_entry`] writes
    /// the header (or the manager drops). A second creator fails with a clear
    /// "already in use" error instead of writing a second same-id file.
    pub fn create_with_id(cwd: &str, session_dir: &Path, id: &str) -> crate::Result<Self> {
        assert_valid_session_id(id)?;
        #[cfg(feature = "session")]
        {
            // Threads in one process share the pid, so the file lock alone can
            // be raced by two local creators (the duplicate-id regression).
            // Serialize the whole claim+construct section in-process; the
            // on-disk claim still fences other processes.
            static CREATE_SERIAL: std::sync::Mutex<()> = std::sync::Mutex::new(());
            let _create_serial = CREATE_SERIAL
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if let Some(path) = Self::find_session_by_id(session_dir, id) {
                anyhow::bail!("Session already exists with id '{id}': {}", path.display());
            }
            if !session_dir.as_os_str().is_empty() {
                std::fs::create_dir_all(session_dir)?;
            }
            let create_lock = Self::acquire_create_lock(session_dir, id)?;
            // Re-check after claiming: a creator that flushed and released
            // its claim in between must not be shadowed by a second file.
            if let Some(path) = Self::find_session_by_id(session_dir, id) {
                drop(create_lock);
                anyhow::bail!("Session already exists with id '{id}': {}", path.display());
            }
            let mut manager = Self::new(
                cwd,
                session_dir,
                None,
                true,
                Some(NewSessionOptions {
                    id: Some(id.to_owned()),
                    parent_session: None,
                }),
                None,
            )?;
            manager.create_lock = Some(create_lock);
            Ok(manager)
        }
        #[cfg(not(feature = "session"))]
        {
            Self::new(
                cwd,
                session_dir,
                None,
                true,
                Some(NewSessionOptions {
                    id: Some(id.to_owned()),
                    parent_session: None,
                }),
                None,
            )
        }
    }

    /// Open a specific session file (replays and repairs a missing trailing
    /// newline). The constructor cwd comes from the session header, or from
    /// `process.cwd()` when the file has no header (upstream `open`: an empty
    /// file being initialized must not adopt the file's directory as cwd).
    /// Open a session TAIL-FIRST (pir extension, the large-session path): only
    /// a byte- and entry-capped tail window is parsed and resident; the skipped
    /// prefix stays on disk and is reachable through
    /// [`Self::for_each_prefix_entry`] (streaming, one entry at a time) or
    /// [`Self::widen_to_full`].
    ///
    /// Falls back to [`Self::open`] (the full streaming load) when the file is
    /// empty, cannot be mapped, or fits entirely inside the caps — so a small
    /// session is byte-for-byte the normal open.
    ///
    /// Correctness rules for a paged manager:
    ///
    /// - the projection/context APIs see the RESIDENT WINDOW only; a caller
    ///   that needs the whole transcript must call [`Self::widen_to_full`]
    ///   (which materializes the prefix, the cost the paged mode exists to
    ///   avoid) — nothing silently reports a truncated transcript as complete:
    ///   [`Self::is_paged`] is the flag to check;
    /// - writes APPEND (the file is append-only); any REWRITE (migration,
    ///   branch-to-new-file) is refused with an error instead of dropping the
    ///   prefix;
    /// - [`Self::unparsed_raw_lines`] carries the window's undeserializable
    ///   lines only; the prefix is untouched and never rewritten.
    #[cfg(feature = "session")]
    pub fn open_paged(
        path: impl AsRef<Path>,
        max_bytes: usize,
        max_entries: usize,
    ) -> crate::Result<Self> {
        let path = path.as_ref().to_path_buf();
        let page = tail_page::SessionTailPage::open(&path, max_bytes, max_entries)?;
        let Some(page) = page else {
            return Self::open(&path);
        };
        let stats = page.stats();
        if stats.whole_file {
            // The page covers the file: the normal open is identical.
            return Self::open(&path);
        }
        // The PAGED open deliberately skips the full loader, which is also
        // where a torn trailing line is repaired (upstream appends the missing
        // newline). Without this repair the manager's next append would
        // concatenate its JSON onto the unterminated last line, and EVERY
        // later load would lose both entries (the joined line no longer
        // parses). A crash between the line write and its newline is exactly
        // the state this recovers.
        repair_missing_trailing_newline(&path)?;
        let cwd = std::env::current_dir()
            .map(|dir| dir.to_string_lossy().into_owned())
            .unwrap_or_else(|_| ".".to_owned());
        let mut manager = Self::new(
            &cwd,
            path.parent().unwrap_or(Path::new(".")),
            None,
            true,
            None,
            None,
        )?;
        // The header comes from the FILE'S first line (a bounded probe), not
        // from the page: a tail page of a huge session does not contain it, and
        // loading a header-less entry list would make `load_entries` fall back
        // to `new_session` — inventing a fresh id/cwd for an existing session.
        // Prepending the real header keeps `header()`, `id()`, `cwd()`, the
        // migration check and the print host's JSON header line correct.
        //
        // INVARIANT (Arc hand-over): the page's entries are adopted by
        // reference-count bump. The old shape deep-cloned every resident entry
        // (`entry.as_ref().clone()`) and then re-wrapped the copies in fresh
        // `Arc`s, so a paged open of a tool-result-heavy window paid a full
        // copy of the transcript it had just parsed.
        let mut entries: Vec<Arc<FileEntry>> = Vec::with_capacity(page.entries().len() + 1);
        match page.file_header() {
            Some(header) => entries.push(Arc::new(FileEntry::Session(header))),
            None => {
                anyhow::bail!(
                    "Cannot open paged: session file has no header: {}",
                    path.display()
                );
            }
        }
        entries.extend(page.entries().iter().cloned());
        // ARM the paged state and the file path BEFORE loading: the load runs
        // the migration check, and a v1/v2 session wants to REWRITE the file
        // (which would drop the unread prefix). Armed first, that rewrite hits
        // the guard and the open fails loudly; armed later it would silently
        // migrate in memory while the file kept its old version.
        manager.session_file = Some(path.clone());
        manager.refresh_writer_lock();
        manager.paged = Some(PagedWindow {
            page_start: page.page_start(),
            // The repair above may have appended one newline byte; the cursor
            // cap is the CURRENT file length (nothing else reads it).
            file_bytes: std::fs::metadata(&path)
                .map(|metadata| metadata.len())
                .unwrap_or_else(|_| page.file_len()),
            parsed_entries: stats.parsed_entries,
        });
        manager.unparsed_raw_lines = page.unparsed_lines().to_vec();
        // The full loader warns per skipped line with its line number; a tail
        // page does not know the absolute line numbers of its window, so the
        // paged open at least names the count and the first skipped row
        // (PIR-BIN-092: a product of the load must never be silently missing
        // rows it saw in the file).
        if let Some(first) = manager.unparsed_raw_lines.first() {
            tracing::warn!(
                "session {}: skipping {} undeserializable line(s) inside the \
                 resident tail window (earlier resident history is kept; the raw \
                 lines stay in the file): {}",
                path.display(),
                manager.unparsed_raw_lines.len(),
                unparsed_line_preview(first)
            );
        }
        manager.page_cache = Some(Arc::new(page_cache::PageCache::new(
            page_cache::DEFAULT_PAGE_CACHE_PAGES,
            page_cache::DEFAULT_PAGE_CACHE_BYTES,
        )));
        manager.load_shared_entries(entries, None)?;
        manager.flushed = true;
        // One INFO line per paged open (a rare, meaningful event): the
        // counters that prove only the tail window was parsed —
        // `page_bytes` vs `file_bytes` (the skipped prefix is
        // `skipped_bytes`), and the resident entry count. `RUST_LOG` /
        // `--verbose` surfaces it for the big-session probe.
        tracing::info!(
            path = %path.display(),
            page_bytes = stats.page_bytes,
            skipped_bytes = stats.skipped_bytes,
            file_bytes = stats.file_bytes,
            parsed_entries = stats.parsed_entries,
            parsed_lines = stats.parsed_lines,
            "session opened paged (tail window resident; the prefix stays on disk)"
        );
        Ok(manager)
    }

    /// Whether this manager holds only a tail window (see [`Self::open_paged`]).
    pub fn is_paged(&self) -> bool {
        self.paged.is_some()
    }

    /// The paged-open window, when any.
    pub fn paged_window(&self) -> Option<PagedWindow> {
        self.paged
    }

    /// Enable bounded live-session retention (PIR-SDK-018): between prompts a
    /// durable session keeps at most this many bytes/entries resident; the
    /// next prompt widens from the append-only file. `None` (default) keeps
    /// the upstream whole-transcript residency.
    pub fn enable_live_tail_trim(&mut self, max_bytes: usize, max_entries: usize) {
        self.live_tail_trim = Some((max_bytes.max(1), max_entries.max(1)));
    }

    /// Disable bounded live-session retention.
    pub fn disable_live_tail_trim(&mut self) {
        self.live_tail_trim = None;
    }

    /// The configured live-tail budget, when enabled.
    pub fn live_tail_trim(&self) -> Option<(usize, usize)> {
        self.live_tail_trim
    }

    /// Whether the resident tail window was armed by [`Self::trim_resident_tail`]
    /// rather than a user [`Self::open_paged`] (whole-transcript read paths
    /// widen this manager transparently).
    pub fn is_live_trimmed(&self) -> bool {
        self.live_trimmed
    }

    /// Drop the persisted prefix from memory, keeping only the newest tail
    /// window (PIR-SDK-018). The session file is untouched (append-only), so
    /// `widen_to_full` restores the whole transcript on demand and a reopen
    /// sees the complete history. Returns whether anything was trimmed.
    ///
    /// Only a flushed manager is eligible: trimming before the first write
    /// has no file to re-read. A user-opened paged window is already bounded
    /// and is left alone; a LIVE-trimmed manager may be re-trimmed so the
    /// tail stays bounded as new turns are appended (PIR-SDK-018 R46).
    #[cfg(feature = "session")]
    pub fn trim_resident_tail(
        &mut self,
        max_bytes: usize,
        max_entries: usize,
    ) -> crate::Result<bool> {
        if (self.paged.is_some() && !self.live_trimmed)
            || !self.flushed
            || self.live_tail_trim.is_none()
        {
            return Ok(false);
        }
        let Some(path) = self.session_file.clone() else {
            return Ok(false);
        };
        // Header + resident entries; the page's own cap applies to entries
        // excluding the prepended header exactly like `open_paged`.
        if self.file_entries.len() <= max_entries.max(1) {
            return Ok(false);
        }
        self.sync_now()?;
        let Some(page) = SessionTailPage::open(&path, max_bytes.max(1), max_entries.max(1))? else {
            return Ok(false);
        };
        let stats = page.stats();
        if stats.whole_file {
            return Ok(false);
        }
        // PIR-SDK-024: a compaction entry is the model's checkpoint summary
        // for the prefix. The tail window may start AFTER it (a 100-round
        // manual cadence and a 128-entry tail), so carry the newest compaction
        // entry as an extra ANCHOR next to the newest tail entries instead of
        // refusing the trim: the checkpoint stays in the prompt context while
        // the summarized prefix is dropped, and the resident list stays
        // bounded between compactions. The anchor is one entry beyond the
        // entry budget by design (a checkpoint, not transcript content).
        let anchor_entry = self
            .file_entries
            .iter()
            .rev()
            .find_map(|entry| match entry.as_ref() {
                FileEntry::Compaction(compaction) => {
                    Some((compaction.id.clone(), Arc::clone(entry)))
                }
                _ => None,
            });
        let anchor = anchor_entry.filter(|(id, _)| {
            !page
                .entries()
                .iter()
                .any(|entry| entry.id() == Some(id.as_str()))
        });
        let header = self
            .file_entries
            .iter()
            .find(|entry| entry.is_header())
            .cloned();
        let mut entries: Vec<Arc<FileEntry>> =
            Vec::with_capacity(page.entries().len() + usize::from(anchor.is_some()) + 1);
        if let Some(header) = header {
            entries.push(header);
        }
        if let Some((_, anchor)) = &anchor {
            entries.push(Arc::clone(anchor));
        }
        entries.extend(page.entries().iter().cloned());
        self.file_entries = entries;
        self.unparsed_raw_lines = page.unparsed_lines().to_vec();
        self.paged = Some(PagedWindow {
            page_start: page.page_start(),
            file_bytes: std::fs::metadata(&path)
                .map(|metadata| metadata.len())
                .unwrap_or(stats.file_bytes),
            parsed_entries: stats.parsed_entries,
        });
        self.resident_anchor_id = anchor.map(|(id, _)| id);
        self.page_cache = Some(Arc::new(page_cache::PageCache::new(
            page_cache::DEFAULT_PAGE_CACHE_PAGES,
            page_cache::DEFAULT_PAGE_CACHE_BYTES,
        )));
        self.build_index();
        self.live_trimmed = true;
        Ok(true)
    }

    /// The entries of the resident tail window, oldest first (only the window
    /// of a paged manager; the full list otherwise).
    pub fn resident_entries(&self) -> &[Arc<FileEntry>] {
        &self.file_entries
    }

    /// The storage generation of the resident list (see the field): bumped by
    /// every [`Self::build_index`]. Consumer caches keyed on the storage
    /// IDENTITY include it so a same-path reload of an externally edited file
    /// invalidates them (PIR-BIN-105).
    pub fn storage_generation(&self) -> u64 {
        self.storage_generation
    }

    /// Stream the SKIPPED prefix, one entry at a time (bounded memory: a 1 MiB
    /// read buffer plus one parsed line). Entries that fail to parse are
    /// skipped, like the loader skips them into `unparsed_raw`. Returns the
    /// number of entries visited.
    ///
    /// `callback` receives each entry by value so the caller can materialize
    /// its messages, summarize them and drop them; the entry is not retained
    /// here.
    #[cfg(feature = "session")]
    pub fn for_each_prefix_entry<F>(&self, mut callback: F) -> crate::Result<usize>
    where
        F: FnMut(FileEntry),
    {
        let Some(paged) = self.paged.as_ref() else {
            return Ok(0);
        };
        let Some(path) = self.session_file.as_ref() else {
            return Ok(0);
        };
        use std::io::Read;
        let mut file = std::fs::File::open(path)?;
        // 64 KiB, not the loader's 1 MiB buffer: the prefix is scanned once
        // per consumer (usage totals, virtual-model restore, recorded system
        // messages — three-plus reads per build), and the whole 1 MiB read is
        // appended into `pending` before its lines are processed, so the big
        // buffer grew both allocations AND the drain-retaining `pending` to
        // ~2 MiB per scan. 64 KiB keeps the same streaming guarantees (the
        // cap is per line, not per read) at 1/32nd of the transient footprint.
        let mut buffer = vec![0u8; PREFIX_SCAN_BUFFER_SIZE];
        let mut pending: Vec<u8> = Vec::new();
        // Same `scanned` cursor as `load_entries_from_file`: only the bytes a
        // read appends are searched for the next newline.
        let mut scanned = 0usize;
        let mut header_version: Option<u32> = None;
        let mut visited = 0usize;
        let mut consumed = 0u64;
        // PIR-SDK-024: the pinned compaction checkpoint is resident although
        // its line lies before `page_start`; skip it here so a prefix walk plus
        // the resident list enumerate every entry exactly once.
        let resident_anchor_id = self.resident_anchor_id.as_deref();
        while consumed < paged.page_start {
            let read = file.read(&mut buffer)?;
            if read == 0 {
                break;
            }
            let limit = ((paged.page_start - consumed) as usize).min(read);
            pending.extend_from_slice(&buffer[..limit]);
            consumed += limit as u64;
            let mut line_start = 0usize;
            while let Some(relative) = find_session_newline(&pending[line_start + scanned..]) {
                let end = line_start + scanned + relative;
                // A TERMINATED over-long line must fail like an unterminated
                // one (the check after the drain): the cap bounds a single
                // line's allocation, and a 32 MiB+ line closed by a newline
                // would otherwise be parsed and dropped without tripping it.
                if end - line_start > MAX_PREFIX_ENTRY_LINE_BYTES {
                    anyhow::bail!(
                        "session {} holds an over-long entry line (>{MAX_PREFIX_ENTRY_LINE_BYTES} bytes) before the resident window",
                        path.display()
                    );
                }
                let text = String::from_utf8_lossy(&pending[line_start..end]);
                if let Some(entry) = parse_entry_line_with_version(&text, header_version) {
                    if header_version.is_none() {
                        if let Some(header) = entry.as_header() {
                            header_version = Some(header.version.unwrap_or(1));
                        }
                    }
                    // The anchor stays resident; skip its prefix copy.
                    if resident_anchor_id.is_none() || entry.id() != resident_anchor_id {
                        visited += 1;
                        callback(entry);
                    }
                }
                line_start = end + 1;
                scanned = 0;
            }
            pending.drain(..line_start);
            scanned = pending.len();
            if pending.len() > MAX_PREFIX_ENTRY_LINE_BYTES {
                anyhow::bail!(
                    "session {} holds an over-long entry line (>{MAX_PREFIX_ENTRY_LINE_BYTES} bytes) before the resident window",
                    path.display()
                );
            }
        }
        Ok(visited)
    }

    /// Byte cursor of the oldest RESIDENT entry (the paged window's start):
    /// the point a "load more" step walks back from. `None` when the session is
    /// not paged (nothing older on disk) or holds no prefix.
    pub fn prefix_cursor(&self) -> Option<u64> {
        self.paged
            .as_ref()
            .map(|paged| paged.page_start)
            .filter(|cursor| *cursor > 0)
    }

    /// Parse the NEXT OLDER chunk of the skipped prefix, newest-first chunking:
    /// the newest `max_bytes` / `max_entries` of `[0, cursor)`. Bounded by the
    /// same caps as [`SessionTailPage::open`] and — like it — never a
    /// whole-prefix scan; the returned page's
    /// [`SessionTailPage::page_start`] is the cursor for the next step.
    ///
    /// Served from the manager's bounded page cache when the same
    /// `(cursor, caps)` was read (or prefetched) before; a hit returns the
    /// cached parsed entries without touching the file. Concurrent reads of
    /// one key are coalesced onto a single parse.
    ///
    /// `None` for a non-paged session or when the cursor is already the file
    /// start.
    #[cfg(feature = "session")]
    pub fn read_older_page(
        &self,
        cursor: u64,
        max_bytes: usize,
        max_entries: usize,
    ) -> crate::Result<Option<tail_page::SessionTailPage>> {
        let Some(paged) = self.paged.as_ref() else {
            return Ok(None);
        };
        if cursor == 0 {
            return Ok(None);
        }
        let Some(path) = self.session_file.as_ref() else {
            return Ok(None);
        };
        let limit = cursor.min(paged.file_bytes);
        if let Some(cache) = self.page_cache.as_ref() {
            let key = page_cache::PageCacheKey::new(path.clone(), limit, max_bytes, max_entries);
            return Ok(cache
                .get_or_load(key)?
                .map(tail_page::SessionTailPage::from_cached));
        }
        tail_page::SessionTailPage::open_window(path, Some(limit), max_bytes, max_entries)
    }

    /// Prefetch the page [`Self::read_older_page`] would read for `cursor` on
    /// a background thread, so the scroll-up read that follows is a cache hit.
    ///
    /// Returns whether a prefetch thread was started: `false` when the session
    /// is not paged, the cursor is the file start, the page is already cached
    /// or a load/prefetch for the same key is already in flight. Safe (and
    /// cheap) to call repeatedly from the UI's near-top trigger — the cache
    /// dedupes.
    #[cfg(feature = "session")]
    pub fn prefetch_older_page(&self, cursor: u64, max_bytes: usize, max_entries: usize) -> bool {
        let Some(paged) = self.paged.as_ref() else {
            return false;
        };
        if cursor == 0 {
            return false;
        }
        let Some(path) = self.session_file.as_ref() else {
            return false;
        };
        let Some(cache) = self.page_cache.as_ref() else {
            return false;
        };
        let limit = cursor.min(paged.file_bytes);
        cache.prefetch(page_cache::PageCacheKey::new(
            path.clone(),
            limit,
            max_bytes,
            max_entries,
        ))
    }

    /// Whether the page for `(cursor, caps)` is currently in the repage cache
    /// (test/diagnostic helper; a successful [`Self::prefetch_older_page`] is
    /// observable here once its background thread completes).
    #[cfg(feature = "session")]
    pub fn is_older_page_cached(&self, cursor: u64, max_bytes: usize, max_entries: usize) -> bool {
        let Some(paged) = self.paged.as_ref() else {
            return false;
        };
        let Some(path) = self.session_file.as_ref() else {
            return false;
        };
        let Some(cache) = self.page_cache.as_ref() else {
            return false;
        };
        let limit = cursor.min(paged.file_bytes);
        cache.contains(&page_cache::PageCacheKey::new(
            path.clone(),
            limit,
            max_bytes,
            max_entries,
        ))
    }

    /// Cache counters of a paged manager (`None` for a full/in-memory one).
    #[cfg(feature = "session")]
    pub fn older_page_cache_stats(&self) -> Option<page_cache::PageCacheStats> {
        self.page_cache.as_ref().map(|cache| cache.stats())
    }

    /// Materialize the skipped prefix into the resident entry list (the FULL
    /// view) and clear the paged flag. This is the documented escape hatch for
    /// a consumer that genuinely needs the whole transcript in memory; it costs
    /// the whole prefix (the reason paged mode exists).
    #[cfg(feature = "session")]
    pub fn widen_to_full(&mut self) -> crate::Result<()> {
        if let Some(stall) = self.widen_stall.take() {
            std::thread::sleep(stall);
        }
        if self.paged.is_none() {
            return Ok(());
        }
        let Some(path) = self.session_file.clone() else {
            self.paged = None;
            return Ok(());
        };
        let mut loaded = load_entries_from_file(&path)?;
        self.unparsed_raw_lines = std::mem::take(&mut loaded.unparsed_lines);
        let entries = loaded.into_shared_entries();
        self.load_shared_entries(entries, None)?;
        self.flushed = true;
        self.paged = None;
        self.live_trimmed = false;
        self.resident_anchor_id = None;
        // The whole transcript is resident now; cached prefix pages are dead
        // weight (and may hold `Arc`s into the old window).
        self.page_cache = None;
        Ok(())
    }

    #[cfg(feature = "session")]
    pub fn open(path: impl AsRef<Path>) -> crate::Result<Self> {
        Self::open_with(path, None, None)
    }

    /// Open a specific session file with the upstream
    /// `SessionManager.open(path, sessionDir, cwdOverride)` overrides:
    /// `session_dir` replaces the storage directory, `cwd_override` replaces
    /// the header cwd (default: the header cwd, else the process cwd). The SDK
    /// extension bridge (`agent_session::ext_session_ops`) exposes this face.
    ///
    /// v1.8.0 (`9063e9d1f`): a `None` directory means the HEADER CWD's default
    /// directory — NOT the opened file's parent. A session file can live
    /// anywhere (an imported or hand-moved transcript); adopting its parent
    /// would make the next branch/fork write into that arbitrary directory
    /// instead of the project's own session store. The upstream constructor
    /// classifies a directory equal to the default as default storage, so
    /// passing it explicitly is the same as omitting it.
    #[cfg(feature = "session")]
    pub fn open_with(
        path: impl AsRef<Path>,
        session_dir: Option<&Path>,
        cwd_override: Option<&str>,
    ) -> crate::Result<Self> {
        let path = path.as_ref();
        let cwd = match cwd_override {
            Some(cwd) => resolve_path_str(cwd),
            None => read_session_header_bounded(path)
                .ok()
                .flatten()
                .map(|header| header.cwd)
                .unwrap_or_else(current_cwd_string),
        };
        let dir = session_dir
            .map(Path::to_path_buf)
            .unwrap_or_else(|| default_session_dir_path(&cwd));
        let mut manager = Self::new(&cwd, &dir, Some(path.to_path_buf()), true, None, None)?;
        // `load_entries` adopts the header cwd during construction; an explicit
        // override must win for the rest of this manager's lifetime (the TUI
        // "continue in current cwd" path relies on it).
        if let Some(cwd) = cwd_override {
            manager.cwd = resolve_path_str(cwd);
        }
        Ok(manager)
    }

    /// Path of the most recent session in `session_dir` (`None` = no header-cwd
    /// filter), without materializing a listing.
    ///
    /// This is the cheap twin of `Self::list_sessions(dir, cwd)` + `.first()`:
    /// the same candidate rule (`.jsonl`, regular file, mtime) and the same
    /// order (modified time descending, name descending on ties, via
    /// [`find_most_recent_session`]), but only the candidates that can still win
    /// get their header read — and only until the first one whose header cwd
    /// matches. `--continue` and headless `-r`, which want exactly the picker's
    /// default row, used to peek EVERY session file in the directory (message
    /// count, first message, the lazy corpus marker) to then keep only the
    /// first entry: a directory of N large sessions paid N full-file scans for
    /// one path.
    #[cfg(feature = "session")]
    pub fn find_recent_session_path(session_dir: &Path, cwd: Option<&str>) -> Option<PathBuf> {
        find_most_recent_session(session_dir, cwd)
    }

    /// Open the most recent session in `session_dir` whose header `cwd`
    /// matches; create a new one when there is none (upstream
    /// `continueRecent`).
    #[cfg(feature = "session")]
    pub fn continue_recent(session_dir: impl AsRef<Path>, cwd: &str) -> crate::Result<Self> {
        let session_dir = session_dir.as_ref();
        // Upstream: a custom session dir filters by header cwd (it may hold
        // sessions for several projects); the default dir is cwd-encoded, so
        // no filter is needed (see `is_default_session_dir`).
        let recent = if is_default_session_dir(session_dir, cwd) {
            find_most_recent_session(session_dir, None)
        } else {
            find_most_recent_session(session_dir, Some(cwd))
        };
        match recent {
            Some(path) => Self::open(path),
            None => Self::create(cwd, session_dir),
        }
    }

    /// Fork a source session file into `session_dir` under the *target* cwd
    /// (upstream `SessionManager.forkFrom`: new id, `parentSession` pointing
    /// at the source path, full non-header history copied verbatim).
    #[cfg(feature = "session")]
    pub fn fork_from_source(
        source_path: &Path,
        target_cwd: &str,
        session_dir: &Path,
        new_id: Option<&str>,
    ) -> crate::Result<Self> {
        if let Some(id) = new_id {
            assert_valid_session_id(id)?;
        }
        // Upstream `forkFrom` resolves the source path before loading it and
        // stores that resolved path in `parentSession`; a relative argument
        // must not leak into the fork header (a consumer opening it from
        // another cwd could not find the parent).
        let resolved_source = resolve_path_str(&source_path.to_string_lossy());
        let source_path = Path::new(&resolved_source);
        let loaded = load_entries_from_file(source_path)?;
        // Emptiness probe over the parsed lines: no entry is cloned (the fork
        // still needs `loaded.lines`/`parsed` aligned below).
        if loaded.parsed.iter().flatten().next().is_none() {
            anyhow::bail!(
                "Cannot fork: source session file is empty or invalid: {}",
                source_path.display()
            );
        }
        if !loaded.header_valid {
            anyhow::bail!(
                "Cannot fork: source session has no header: {}",
                source_path.display()
            );
        }
        std::fs::create_dir_all(session_dir)?;
        let id = new_id.map(str::to_owned).unwrap_or_else(new_session_id);
        // A fork with an explicit id must obey the same one-file-per-id rule
        // as `create_with_id`: claim the id until the fork's file is renamed
        // into place (the fork writes eagerly, so the claim is short-lived).
        let create_lock = if new_id.is_some() {
            if let Some(path) = Self::find_session_by_id(session_dir, &id) {
                anyhow::bail!("Session already exists with id '{id}': {}", path.display());
            }
            Some(Self::acquire_create_lock(session_dir, &id)?)
        } else {
            None
        };
        let timestamp = iso_from_ms(now_ms());
        let file_timestamp = timestamp.replace([':', '.'], "-");
        let destination = session_dir.join(format!("{file_timestamp}_{id}.jsonl"));
        let mut header = SessionHeader::new(id.clone(), resolve_path_str(target_cwd), timestamp);
        header.parent_session = Some(source_path.to_string_lossy().into_owned());
        let mut content = serde_json::to_string(&FileEntry::Session(header))?;
        content.push('\n');
        for (raw, parsed) in loaded.unparsed_raw.iter().zip(&loaded.parsed) {
            match parsed {
                Some(entry) if !entry.is_header() => {
                    content.push_str(&serde_json::to_string(entry)?);
                    content.push('\n');
                }
                // Undeserializable lines are carried verbatim so the fork
                // never loses source data (upstream drops them with the
                // parsed-entries copy; pir preserves the raw text). `raw` is
                // Some exactly for those lines (blank lines stay None).
                None => {
                    if let Some(line) = raw {
                        content.push_str(line);
                        content.push('\n');
                    }
                }
                _ => {}
            }
        }
        // Atomic fork write: a crash mid-copy must never leave a truncated
        // destination that later looks like a real session (and would be
        // listed/opened as one). The temp is same-directory and exclusive;
        // fsync precedes the rename, and the parent directory is synced after
        // it on Unix. A failed write/rename leaves the previous destination
        // (if any) intact and only removes this attempt's temp.
        let (mut file, tmp_path) = create_new_rewrite_temp(&destination)?;
        let write_result: crate::Result<()> = (|| {
            file.write_all(content.as_bytes())?;
            file.flush()?;
            file.sync_all()?;
            Ok(())
        })();
        drop(file);
        let write_result = write_result.and_then(|()| {
            std::fs::rename(&tmp_path, &destination)?;
            sync_parent_dir(&destination);
            Ok(())
        });
        if write_result.is_err() {
            let _ = std::fs::remove_file(&tmp_path);
        }
        write_result?;
        // The destination now exists (its header is what `--session-id`
        // discovery reads), so the creation claim can be released.
        drop(create_lock);
        Self::open(destination)
    }

    /// Create an in-memory session (no file persistence), optionally from
    /// entries (upstream `inMemory`).
    pub fn in_memory(cwd: &str, options: Option<NewSessionOptions>) -> crate::Result<Self> {
        Self::new(cwd, Path::new(""), None, false, options, None)
    }

    // ------------------------------------------------------------------
    // Discovery
    // ------------------------------------------------------------------

    /// List the sessions in `session_dir`, most recently modified first.
    ///
    /// When `cwd` is `Some`, only sessions whose header cwd resolves to the
    /// same path are returned. Unreadable or non-upstream-format files are
    /// skipped (best-effort, like upstream `SessionManager.list`). Beyond the
    /// header, a bounded peek populates `name`, `first_message`,
    /// `message_count`, and `parent_session_path` (upstream `buildSessionInfo`).
    ///
    /// `all_messages_text` receives a lazy corpus descriptor, not the joined
    /// transcript text (R1-L3-013): listing a directory of large sessions
    /// stays O(metadata + header/preview) in resident bytes, and the search
    /// layer streams the file the first time a query must scan its messages.
    #[cfg(feature = "session")]
    pub fn list_sessions(session_dir: &Path, cwd: Option<&str>) -> Vec<SessionSummary> {
        Self::list_sessions_cancellable(session_dir, cwd, None, None).sessions
    }

    /// [`Self::list_sessions`] with progress reporting and a cancel signal
    /// (upstream `listSessions({ onProgress, signal })`,
    /// session-manager.ts:912-973).
    ///
    /// `progress` is invoked once per candidate file with
    /// `(loaded, total, partial)`; `partial` is `Some` on the upstream
    /// publishes — the first file, every [`SESSION_LIST_PUBLISH_INTERVAL`],
    /// and the last — and holds the sessions loaded so far sorted by
    /// activity. `cancel` is polled before each file; when it returns `true`
    /// the scan stops and [`SessionListOutcome::cancelled`] is set, with the
    /// partial list (sorted) still returned. The old two-argument
    /// [`Self::list_sessions`] stays the no-progress, non-cancellable form.
    ///
    /// Directories with at least [`CONCURRENT_LISTING_MIN_FILES`] candidates
    /// are read through the bounded worker pool of
    /// [`Self::list_sessions_concurrent`] (upstream parity,
    /// `MAX_CONCURRENT_SESSION_INFO_LOADS`); smaller directories keep the
    /// sequential loop below, so their progress order (one call per file, in
    /// file order) and their cancel boundaries are exactly the pre-existing
    /// ones. `loaded`/`total` are exact FILE counts in both paths.
    #[cfg(feature = "session")]
    pub fn list_sessions_cancellable(
        session_dir: &Path,
        cwd: Option<&str>,
        mut progress: Option<&mut SessionListProgress<'_>>,
        cancel: Option<&dyn Fn() -> bool>,
    ) -> SessionListOutcome {
        let is_cancelled = || cancel.is_some_and(|cancel| cancel());
        let resolved_cwd = cwd.map(resolve_path_str);
        let Ok(entries) = std::fs::read_dir(session_dir) else {
            return SessionListOutcome::default();
        };
        // Candidates first so `total` is known up front (upstream readdir +
        // `.jsonl` filter before the info loads start). Name-descending order
        // matches upstream's pre-sort; the final order is by modified time.
        //
        // ONE `Path::metadata` per candidate, AFTER the extension filter (the
        // filter and the mtime used to be two separate stats, one of them on
        // every non-session file). `Path::metadata` — not
        // `DirEntry::metadata` — follows symlinks, so a symlinked session stays
        // a candidate and sorts by its TARGET file's mtime, the same rule as
        // `find_most_recent_session`; FIFOs/devices/dirs are rejected before
        // any open can block.
        //
        // Accepted TOCTOU: the candidate is opened later by
        // `read_session_listing`; a path swapped for a FIFO between this
        // `metadata` and that `File::open` could still block. Closing that
        // needs an `O_NONBLOCK` open plus an `fstat` check (not done here).
        let mut candidates: Vec<(PathBuf, SystemTime, u64)> = entries
            .flatten()
            .filter(|entry| {
                entry.path().extension().and_then(|value| value.to_str()) == Some("jsonl")
            })
            .filter_map(|entry| {
                let path = entry.path();
                let metadata = path.metadata().ok()?;
                if !metadata.is_file() {
                    return None;
                }
                let modified = metadata.modified().unwrap_or(SystemTime::UNIX_EPOCH);
                Some((path, modified, metadata.len()))
            })
            .collect();
        candidates.sort_by(|a, b| b.0.cmp(&a.0));
        let total = candidates.len();
        if total >= CONCURRENT_LISTING_MIN_FILES {
            return Self::list_sessions_concurrent(
                candidates,
                resolved_cwd.as_deref(),
                progress,
                cancel,
            );
        }
        let mut sessions: Vec<SessionSummary> = Vec::new();
        let mut cancelled = false;
        for (index, (path, modified, file_len)) in candidates.into_iter().enumerate() {
            if is_cancelled() {
                cancelled = true;
                break;
            }
            // One open per file: header, cwd filter, and peek share a reader.
            if let Some((header, peek)) =
                read_session_listing(&path, resolved_cwd.as_deref(), file_len)
            {
                // The listing peek never collects message text; count anything
                // it did materialize so a regression back to the eager corpus
                // trips the seam test.
                SESSION_LISTING_CORPUS_BYTES.with(|bytes| {
                    bytes.set(
                        bytes
                            .get()
                            .saturating_add(peek.all_messages_text.len() as u64),
                    )
                });
                let all_messages_text = lazy_session_corpus_marker(&path, modified, file_len);
                // Upstream `SessionInfo.modified`: the last in-file activity,
                // not the file mtime (PIR-BIN-056). `modified` stays the
                // corpus snapshot fingerprint.
                let activity = peek
                    .last_activity
                    .map(|millis| std::time::UNIX_EPOCH + std::time::Duration::from_millis(millis))
                    .unwrap_or(modified);
                sessions.push(SessionSummary {
                    path,
                    id: header.id,
                    cwd: header.cwd,
                    modified: activity,
                    name: peek.name,
                    first_message: peek.first_message,
                    all_messages_text,
                    message_count: peek.message_count,
                    parent_session_path: header.parent_session,
                });
            }
            let loaded = index + 1;
            // Every file is reported; the partial list only on the upstream
            // publish points (and only when there is something to publish).
            let publish_partial =
                loaded == 1 || loaded % SESSION_LIST_PUBLISH_INTERVAL == 0 || loaded == total;
            if let Some(progress) = progress.as_deref_mut() {
                if publish_partial {
                    // Sort the live list in place instead of deep-cloning every
                    // session summary so far (`path` + `all_messages_text`
                    // strings) for each periodic publish: a directory of N
                    // sessions paid O(N^2/interval) summary copies during one
                    // listing. The final order below is the same sort.
                    sessions.sort_by_key(|session| std::cmp::Reverse(session.modified));
                    progress(loaded, total, Some(&sessions));
                } else {
                    progress(loaded, total, None);
                }
            }
        }
        sessions.sort_by_key(|session| std::cmp::Reverse(session.modified));
        SessionListOutcome {
            sessions,
            cancelled,
        }
    }

    /// Bounded-concurrency listing for a large directory: up to
    /// [`MAX_CONCURRENT_SESSION_INFO_LOADS`] worker threads each pull the next
    /// candidate by index and run the same one-open-per-file
    /// [`read_session_listing`] the sequential path uses (upstream
    /// `buildSessionInfosWithConcurrency` / `mapWithConcurrency`,
    /// session-manager.ts:891-939).
    ///
    /// Results are stored at the candidate's index, so the returned list is in
    /// the same candidate (path-descending) order the sequential path feeds
    /// to the final stable modified-descending sort: mtimes that tie keep the
    /// path-descending order, which makes the listing set/order/fields
    /// byte-identical to the sequential one. `progress` is invoked on the
    /// calling thread once per COMPLETED file (upstream `onLoaded` completion
    /// order); `cancel` is polled on the calling thread while it drains
    /// results and stops the workers before their next file, so a cancelled
    /// scan can still carry the files that were in flight (the upstream
    /// `AbortSignal` behaves the same way).
    #[cfg(feature = "session")]
    fn list_sessions_concurrent(
        candidates: Vec<(PathBuf, SystemTime, u64)>,
        resolved_cwd: Option<&str>,
        mut progress: Option<&mut SessionListProgress<'_>>,
        cancel: Option<&dyn Fn() -> bool>,
    ) -> SessionListOutcome {
        use std::sync::atomic::{AtomicBool, AtomicUsize};
        use std::sync::mpsc::{self, RecvTimeoutError};

        let total = candidates.len();
        // Cancelled before the first file: the sequential path returns an
        // empty partial list without a single progress call, so keep that
        // contract without spawning anything.
        if cancel.is_some_and(|cancel| cancel()) {
            return SessionListOutcome {
                sessions: Vec::new(),
                cancelled: true,
            };
        }
        let mut slots: Vec<Option<SessionSummary>> = Vec::new();
        slots.resize_with(total, || None);
        let stop = AtomicBool::new(false);
        let next = AtomicUsize::new(0);
        let (sender, receiver) =
            mpsc::channel::<(usize, Option<(SessionHeader, SessionInfoPeek)>)>();
        let mut cancelled = false;
        let mut loaded = 0usize;
        std::thread::scope(|scope| {
            for _ in 0..MAX_CONCURRENT_SESSION_INFO_LOADS.min(total) {
                let sender = sender.clone();
                let stop = &stop;
                let next = &next;
                let candidates = &candidates;
                let poll_cancel = cancel.is_some();
                scope.spawn(move || {
                    loop {
                        // The cancel signal is checked before taking the next
                        // file (upstream `signal?.throwIfAborted()` at the
                        // worker loop top).
                        if poll_cancel && stop.load(Ordering::Relaxed) {
                            break;
                        }
                        let index = next.fetch_add(1, Ordering::Relaxed);
                        if index >= total {
                            break;
                        }
                        let (path, _modified, file_len) = &candidates[index];
                        let result = read_session_listing(path, resolved_cwd, *file_len);
                        if sender.send((index, result)).is_err() {
                            break;
                        }
                    }
                });
            }
            // The original sender must drop or the drain loop below would
            // never disconnect after the workers exit.
            drop(sender);
            loop {
                match receiver.recv_timeout(std::time::Duration::from_millis(10)) {
                    Ok((index, result)) => {
                        if loaded < total && cancel.is_some_and(|cancel| cancel()) {
                            cancelled = true;
                            stop.store(true, Ordering::Relaxed);
                        }
                        if let Some((header, peek)) = result {
                            // Same corpus-bytes probe as the sequential loop;
                            // the listing peek never collects text, so this
                            // only pins a regression back to the eager corpus.
                            SESSION_LISTING_CORPUS_BYTES.with(|bytes| {
                                bytes.set(
                                    bytes
                                        .get()
                                        .saturating_add(peek.all_messages_text.len() as u64),
                                )
                            });
                            let (path, modified, file_len) = &candidates[index];
                            let all_messages_text =
                                lazy_session_corpus_marker(path, *modified, *file_len);
                            let activity = peek
                                .last_activity
                                .map(|millis| {
                                    std::time::UNIX_EPOCH + std::time::Duration::from_millis(millis)
                                })
                                .unwrap_or(*modified);
                            slots[index] = Some(SessionSummary {
                                path: path.clone(),
                                id: header.id,
                                cwd: header.cwd,
                                modified: activity,
                                name: peek.name,
                                first_message: peek.first_message,
                                all_messages_text,
                                message_count: peek.message_count,
                                parent_session_path: header.parent_session,
                            });
                        }
                        loaded += 1;
                        // Same publish points as the sequential loop.
                        let publish_partial = loaded == 1
                            || loaded.is_multiple_of(SESSION_LIST_PUBLISH_INTERVAL)
                            || loaded == total;
                        if let Some(progress) = progress.as_deref_mut() {
                            if publish_partial {
                                // Completions arrive out of index order, so the
                                // partial list is collected from the slots and
                                // sorted (upstream publishes a sorted copy
                                // too).
                                let mut partial: Vec<SessionSummary> =
                                    slots.iter().flatten().cloned().collect();
                                partial.sort_by_key(|session| std::cmp::Reverse(session.modified));
                                progress(loaded, total, Some(&partial));
                            } else {
                                progress(loaded, total, None);
                            }
                        }
                    }
                    Err(RecvTimeoutError::Timeout) => {
                        // No completion for 10 ms: the only moment a cancel
                        // signal can be observed while workers are mid-file.
                        if cancel.is_some_and(|cancel| cancel()) {
                            cancelled = true;
                            stop.store(true, Ordering::Relaxed);
                        }
                    }
                    Err(RecvTimeoutError::Disconnected) => break,
                }
            }
        });
        let mut sessions: Vec<SessionSummary> = slots.into_iter().flatten().collect();
        sessions.sort_by_key(|session| std::cmp::Reverse(session.modified));
        SessionListOutcome {
            sessions,
            cancelled,
        }
    }

    /// Header-only listing of the sessions in `session_dir`, most recently
    /// modified first.
    ///
    /// This is the discovery seam for consumers that need only identity and
    /// display metadata (the server's session registry merging on-disk
    /// sessions): it reads the bounded header line plus the latest
    /// `session_info` name and the file's mtime, and never peeks message
    /// lines. [`Self::list_sessions`] keeps its full `SessionSummary` shape
    /// (first message, message count, lazy selector-search corpus source)
    /// unchanged.
    ///
    /// When `cwd` is `Some`, only sessions whose header cwd resolves to the
    /// same path are returned. Unreadable or non-upstream-format files are
    /// skipped (best-effort, like upstream `SessionManager.list`).
    #[cfg(feature = "session")]
    pub fn list_session_headers(
        session_dir: &Path,
        cwd: Option<&str>,
    ) -> Vec<SessionHeaderSummary> {
        if let Some(stall) = take_session_header_listing_stall(session_dir) {
            std::thread::sleep(stall);
        }
        let resolved_cwd = cwd.map(resolve_path_str);
        let Ok(entries) = std::fs::read_dir(session_dir) else {
            return Vec::new();
        };
        // Same candidate rule as `list_sessions_cancellable`: extension filter
        // first, then ONE `Path::metadata` that both rejects non-regular files
        // (FIFOs/devices/dirs, before any open can block) and yields the mtime.
        // `Path::metadata` follows symlinks, so a symlinked session sorts by
        // its TARGET file's mtime — consistent with `find_most_recent_session`.
        // Accepted TOCTOU: `read_session_header_listing` opens the path later;
        // a swap to a FIFO in between could still block (an `O_NONBLOCK` open
        // + `fstat` would be needed to close that window).
        let mut candidates: Vec<(PathBuf, SystemTime, u64)> = entries
            .flatten()
            .filter(|entry| {
                entry.path().extension().and_then(|value| value.to_str()) == Some("jsonl")
            })
            .filter_map(|entry| {
                let path = entry.path();
                let metadata = path.metadata().ok()?;
                if !metadata.is_file() {
                    return None;
                }
                let modified = metadata.modified().unwrap_or(SystemTime::UNIX_EPOCH);
                Some((path, modified, metadata.len()))
            })
            .collect();
        candidates.sort_by(|a, b| b.0.cmp(&a.0));
        let mut sessions: Vec<SessionHeaderSummary> = Vec::new();
        for (path, modified, file_len) in candidates {
            if let Some((header, name)) =
                read_session_header_listing(&path, resolved_cwd.as_deref(), file_len)
            {
                sessions.push(SessionHeaderSummary {
                    path: path.clone(),
                    id: header.id,
                    cwd: header.cwd,
                    modified: session_last_activity(&path, file_len, modified),
                    name,
                });
            }
        }
        sessions.sort_by_key(|session| std::cmp::Reverse(session.modified));
        sessions
    }

    /// Disk usage of one session directory: the number of session files and
    /// their total size in bytes. Uses `read_dir` + `metadata` only — file
    /// CONTENTS are never opened, so this is safe on a directory of
    /// transcript-sized sessions (a usage reporter must not pay a full scan).
    pub fn disk_usage(session_dir: &Path) -> SessionDiskUsage {
        let mut usage = SessionDiskUsage::default();
        let Ok(entries) = std::fs::read_dir(session_dir) else {
            return usage;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            if path.extension().and_then(|value| value.to_str()) != Some("jsonl") {
                continue;
            }
            // `DirEntry::metadata` does not follow symlinks on all platforms;
            // `fs::metadata` measures the linked file, which is what a usage
            // figure should report. Either way no file content is read.
            let Ok(metadata) = std::fs::metadata(&path) else {
                continue;
            };
            if !metadata.is_file() {
                continue;
            }
            usage.sessions += 1;
            usage.bytes = usage.bytes.saturating_add(metadata.len());
        }
        usage
    }

    /// Filter an already-computed listing by header cwd, without re-reading
    /// any file. The `/resume` flow used to call [`Self::list_sessions`]
    /// twice (once filtered, once unfiltered); one unfiltered scan followed by
    /// this in-memory filter is the single-pass equivalent.
    ///
    /// Only lightweight fields are copied: a listing's `all_messages_text` is
    /// a lazy descriptor (R1-L3-013), never a full corpus, so this filter does
    /// not duplicate transcript text. [`session_filter_corpus_bytes`] exposes
    /// the copied `all_messages_text` volume as a test seam.
    pub fn filter_sessions_by_cwd(sessions: &[SessionSummary], cwd: &str) -> Vec<SessionSummary> {
        let resolved_cwd = resolve_path_str(cwd);
        sessions
            .iter()
            .filter(|session| session_cwd_matches(Some(&session.cwd), &resolved_cwd))
            .map(|session| {
                SESSION_FILTER_CORPUS_BYTES.with(|bytes| {
                    bytes.set(
                        bytes
                            .get()
                            .saturating_add(session.all_messages_text.len() as u64),
                    )
                });
                session.clone()
            })
            .collect()
    }

    /// Find a session file by exact header id (upstream
    /// `SessionManager.findById`; best-effort like [`Self::list_sessions`]).
    #[cfg(feature = "session")]
    pub fn find_session_by_id(session_dir: &Path, id: &str) -> Option<PathBuf> {
        if !session_dir.exists() {
            return None;
        }
        let entries = std::fs::read_dir(session_dir).ok()?;
        for entry in entries.flatten() {
            let path = entry.path();
            if path.extension().and_then(|value| value.to_str()) != Some("jsonl") {
                continue;
            }
            // Never open a FIFO/device/directory: only regular files (or
            // symlinks to one, since `Path::metadata` follows links) are
            // session candidates.
            if !path.metadata().is_ok_and(|meta| meta.is_file()) {
                continue;
            }
            if read_session_header_for_discovery(&path).is_some_and(|header| header.id == id) {
                return Some(path);
            }
        }
        None
    }

    // ------------------------------------------------------------------
    // `session`-feature-off twins
    //
    // Same names and signatures as the persistence versions above, with the
    // documented in-memory degradation: every constructor still yields a
    // USABLE manager (so a caller can build an agent and run it), but nothing
    // is written to disk and no session file is ever claimed.
    // ------------------------------------------------------------------

    /// `session` off: paged reads need the `memmap2` tail reader, so this
    /// reports the typed disabled error instead of pretending to have a page.
    #[cfg(not(feature = "session"))]
    pub fn open_paged(
        path: impl AsRef<Path>,
        max_bytes: usize,
        max_entries: usize,
    ) -> crate::Result<Self> {
        let _ = (path, max_bytes, max_entries);
        Err(anyhow::anyhow!(SESSION_PERSISTENCE_DISABLED))
    }

    /// `session` off: nothing was paged, so there is no prefix to stream.
    #[cfg(not(feature = "session"))]
    pub fn for_each_prefix_entry<F>(&self, mut callback: F) -> crate::Result<usize>
    where
        F: FnMut(FileEntry),
    {
        let _ = &mut callback;
        Ok(0)
    }

    /// `session` off: no paged window, hence no older page on disk. The
    /// returned type is the [`SessionTailPage`] stub so the signature matches
    /// the persistence build exactly; the value is always `None`.
    #[cfg(not(feature = "session"))]
    pub fn read_older_page(
        &self,
        cursor: u64,
        max_bytes: usize,
        max_entries: usize,
    ) -> crate::Result<Option<SessionTailPage>> {
        let _ = (cursor, max_bytes, max_entries);
        Ok(None)
    }

    /// `session` off: there is no page reader to prefetch with.
    #[cfg(not(feature = "session"))]
    pub fn prefetch_older_page(&self, cursor: u64, max_bytes: usize, max_entries: usize) -> bool {
        let _ = (cursor, max_bytes, max_entries);
        false
    }

    /// `session` off: nothing is ever cached.
    #[cfg(not(feature = "session"))]
    pub fn is_older_page_cached(&self, cursor: u64, max_bytes: usize, max_entries: usize) -> bool {
        let _ = (cursor, max_bytes, max_entries);
        false
    }

    /// `session` off: a non-paged session is already "full", so widening is a
    /// no-op that succeeds (never an error: nothing was truncated).
    #[cfg(not(feature = "session"))]
    pub fn widen_to_full(&mut self) -> crate::Result<()> {
        // Keep the test-seam field "read" in this build (no paged window can
        // exist without the JSONL reader).
        let _ = self.widen_stall.take();
        Ok(())
    }

    /// `session` off: opening a session FILE requires the JSONL reader.
    #[cfg(not(feature = "session"))]
    pub fn open(path: impl AsRef<Path>) -> crate::Result<Self> {
        let _ = path;
        Err(anyhow::anyhow!(SESSION_PERSISTENCE_DISABLED))
    }

    /// `session` off: see [`Self::open`].
    #[cfg(not(feature = "session"))]
    pub fn open_with(
        path: impl AsRef<Path>,
        session_dir: Option<&Path>,
        cwd_override: Option<&str>,
    ) -> crate::Result<Self> {
        let _ = (path, session_dir, cwd_override);
        Err(anyhow::anyhow!(SESSION_PERSISTENCE_DISABLED))
    }

    /// `session` off: there is nothing on disk to continue, so this starts a
    /// fresh in-memory session (the same result upstream's `continueRecent`
    /// gives on an empty session directory).
    #[cfg(not(feature = "session"))]
    pub fn continue_recent(session_dir: impl AsRef<Path>, cwd: &str) -> crate::Result<Self> {
        tracing::warn!("{SESSION_PERSISTENCE_DISABLED}");
        Self::new(cwd, session_dir.as_ref(), None, true, None, None)
    }

    /// `session` off: forking reads and rewrites session files, so it needs the
    /// JSONL reader/writer.
    #[cfg(not(feature = "session"))]
    pub fn fork_from_source(
        source_path: &Path,
        target_cwd: &str,
        session_dir: &Path,
        new_id: Option<&str>,
    ) -> crate::Result<Self> {
        let _ = (source_path, target_cwd, session_dir, new_id);
        Err(anyhow::anyhow!(SESSION_PERSISTENCE_DISABLED))
    }

    /// `session` off: no listed sessions (one warning explains why).
    #[cfg(not(feature = "session"))]
    pub fn list_sessions(session_dir: &Path, cwd: Option<&str>) -> Vec<SessionSummary> {
        let _ = session_dir;
        let _ = cwd;
        tracing::warn!("{SESSION_PERSISTENCE_DISABLED}");
        Vec::new()
    }

    /// `session` off: there is no JSONL reader, so the header-only listing is
    /// empty (same degradation as [`Self::list_sessions`]).
    #[cfg(not(feature = "session"))]
    pub fn list_session_headers(
        session_dir: &Path,
        cwd: Option<&str>,
    ) -> Vec<SessionHeaderSummary> {
        let _ = session_dir;
        let _ = cwd;
        tracing::warn!("{SESSION_PERSISTENCE_DISABLED}");
        Vec::new()
    }

    /// `session` off: the cancellable twin of [`Self::list_sessions`] reports
    /// the same disabled listing (no sessions, not cancelled).
    #[cfg(not(feature = "session"))]
    pub fn list_sessions_cancellable(
        session_dir: &Path,
        cwd: Option<&str>,
        progress: Option<&mut SessionListProgress<'_>>,
        cancel: Option<&dyn Fn() -> bool>,
    ) -> SessionListOutcome {
        let _ = (progress, cancel);
        SessionListOutcome {
            sessions: Self::list_sessions(session_dir, cwd),
            cancelled: false,
        }
    }

    /// `session` off: no session file can be found.
    #[cfg(not(feature = "session"))]
    pub fn find_session_by_id(session_dir: &Path, id: &str) -> Option<PathBuf> {
        let _ = (session_dir, id);
        tracing::warn!("{SESSION_PERSISTENCE_DISABLED}");
        None
    }

    // ------------------------------------------------------------------
    // Accessors
    // ------------------------------------------------------------------

    /// The planned/actual session file path. The file may not exist yet (the
    /// creation rule defers it to the first user/assistant message).
    pub fn path(&self) -> &Path {
        self.session_file.as_deref().unwrap_or(Path::new(""))
    }

    /// The session file path when persisting (`None` for in-memory sessions).
    pub fn session_file(&self) -> Option<&Path> {
        self.session_file.as_deref()
    }

    pub fn header(&self) -> Option<&SessionHeader> {
        self.file_entries
            .iter()
            .find(|entry| entry.is_header())
            .and_then(|entry| entry.as_header())
    }

    pub fn id(&self) -> &str {
        &self.session_id
    }

    pub fn cwd(&self) -> &str {
        &self.cwd
    }

    /// Upstream `getMissingSessionCwdIssue` (session-cwd.ts:14-33): the stored
    /// session's working directory no longer exists. `None` for in-memory
    /// sessions, a missing header cwd, or an existing directory.
    pub fn missing_session_cwd(&self) -> Option<MissingSessionCwd> {
        let file = self.session_file.as_deref()?;
        let cwd = self.cwd();
        if cwd.is_empty() || Path::new(cwd).exists() {
            return None;
        }
        Some(MissingSessionCwd {
            session_file: file.to_path_buf(),
            session_cwd: cwd.to_owned(),
        })
    }

    pub fn session_dir(&self) -> &Path {
        &self.session_dir
    }

    /// The caller-supplied session directory, or `None` when this manager
    /// stores in the cwd's DEFAULT directory (upstream v1.8.0
    /// `getCustomSessionDir()`, `session-manager.ts:1171-1174`).
    ///
    /// A directory equal to the cwd's default is reported as default storage,
    /// exactly as `list()` and `continueRecent()` treat it, so a caller that
    /// passes the computed default explicitly still gets the unfiltered
    /// listing behavior.
    pub fn get_custom_session_dir(&self) -> Option<&Path> {
        self.custom_session_dir.as_deref()
    }

    /// Whether this manager writes to the cwd's default session directory
    /// (upstream v1.8.0 `usesDefaultSessionDir()`, `session-manager.ts:1176-
    /// 1178`). The cwd-filter split of [`Self::list_sessions`] and
    /// [`Self::continue_recent`] keys on the same fact.
    pub fn uses_default_session_dir(&self) -> bool {
        self.custom_session_dir.is_none()
    }

    pub fn parent_session(&self) -> Option<&str> {
        self.header()?.parent_session.as_deref()
    }

    pub fn leaf_id(&self) -> Option<&str> {
        self.leaf_id.as_deref()
    }

    pub fn entry(&self, id: &str) -> Option<&FileEntry> {
        self.by_id.get(id).map(Arc::as_ref)
    }

    /// All non-header entries in file order (upstream `getEntries`, which
    /// filters `type !== "session"` wherever the header sits).
    ///
    /// PAGED managers ([`Self::open_paged`]): this is the RESIDENT TAIL WINDOW
    /// only (header filtered out), not the whole session — check
    /// [`Self::is_paged`]. A whole-session caller must [`Self::widen_to_full`]
    /// first; a streaming caller can walk the skipped prefix with
    /// [`Self::for_each_prefix_entry`], and tree consumers have the
    /// whole-session [`Self::for_each_tree_row`]. The extension
    /// `ctx.sessionManager` snapshot (`agent_session/session_ctx.rs`) and the
    /// SDK session snapshot (`agent_session/ext_session_ops.rs`, used by
    /// `agent_session/session_store.rs`) read through this method (and
    /// [`Self::branch_entries`] / [`Self::tree`] /
    /// [`Self::build_session_projection`]), so on a paged manager those
    /// snapshots carry the window.
    pub fn entries(&self) -> Vec<FileEntry> {
        self.file_entries
            .iter()
            .filter(|entry| !entry.is_header())
            .map(|entry| FileEntry::clone(entry))
            .collect()
    }

    /// Walk from entry to root, returning all entries in path order (upstream
    /// `getBranch`).
    ///
    /// PAGED managers ([`Self::open_paged`]): the walk starts from the
    /// resident window's leaf and stops where the parent falls outside the
    /// window, so the result is the resident SEGMENT of the branch only — its
    /// oldest entry may still carry a `parent_id` naming a skipped-prefix
    /// entry that is absent from the list. Whole-session callers must
    /// [`Self::widen_to_full`] first ([`Self::for_each_prefix_entry`] streams
    /// entries but cannot rebuild the parent links).
    ///
    /// INVARIANT (no whole-session copy): the walk borrows the live
    /// `Arc<FileEntry>` list and only the path members are cloned — the old
    /// shape deep-cloned EVERY session entry into a temporary list (the whole
    /// transcript, tool results included) just to index it and then clone the
    /// path back out. Per-turn cost drops from two full-session copies to one.
    pub fn branch_entries(&self, from_id: Option<&str>) -> crate::Result<Vec<FileEntry>> {
        let path = self.projected_branch_path(from_id);
        Ok(path.into_iter().cloned().collect())
    }

    /// The leaf path over the CURRENT entry slice, with the PIR-BIN-092
    /// broken-chain bridge applied only when the slice is the whole file.
    /// A paged manager holds just the resident tail; there a parent outside
    /// the slice is the link into the streamed prefix, and bridging would
    /// widen the branch past the window instead of stopping at the boundary
    /// the prefix streamers (`fork_user_messages_streamed`, the paged
    /// consumers) depend on. Callers that reach for `resident_entries()`
    /// should come through here.
    pub fn projected_branch_path(&self, from_id: Option<&str>) -> Vec<&FileEntry> {
        let leaf = from_id.or(self.leaf_id.as_deref());
        projection::build_session_path_indexed(
            &self.file_entries,
            leaf,
            !self.is_paged(),
            Some(&self.entry_positions),
        )
    }

    // ------------------------------------------------------------------
    // Appends
    // ------------------------------------------------------------------

    /// Find the id of the newest branch entry whose stored message matches
    /// `matches` (upstream `_findPersistedMessageEntryId`).
    ///
    /// Walks the branch path by REFERENCE: the turn-end boundary calls this
    /// once per produced message, so cloning the whole transcript path (as
    /// [`Self::branch_entries`] does) would be a per-turn deep copy of every
    /// message.
    fn find_message_entry_id_where(
        &self,
        matches: impl Fn(&StoredMessage) -> bool,
    ) -> Option<String> {
        let path = self.projected_branch_path(None);
        Self::find_message_entry_id_in(&path, matches)
    }

    /// [`Self::find_message_entry_id_where`] over an ALREADY-built branch path.
    ///
    /// The turn-end boundary resolves one assistant message and every tool
    /// result of the turn; rebuilding the path index (one hash map over the
    /// whole session) per message was O(messages x session) work while holding
    /// the session lock.
    fn find_message_entry_id_in(
        path: &[&FileEntry],
        matches: impl Fn(&StoredMessage) -> bool,
    ) -> Option<String> {
        for entry in path.iter().rev() {
            note_turn_entry_lookup_scan();
            let FileEntry::Message(message_entry) = *entry else {
                continue;
            };
            if matches(&message_entry.message) && !message_entry.id.is_empty() {
                return Some(message_entry.id.clone());
            }
        }
        None
    }

    /// The entry id of a persisted ASSISTANT message (upstream
    /// `_findPersistedMessageEntryId`, used by the extension `turn_end`
    /// payload's `messageEntryId`).
    ///
    /// Rust values carry no object identity, so the match uses the fields that
    /// identify the produced turn: content, timestamp, and stop reason. The
    /// per-message sink may stamp provider/model for virtual routing, so those
    /// are deliberately excluded. The newest matching branch entry wins, which
    /// is the entry just persisted for the current turn even when an identical
    /// older message exists.
    pub fn find_persisted_assistant_entry_id(
        &self,
        message: &pir_ai_types::AssistantMessage,
    ) -> Option<String> {
        self.find_message_entry_id_where(|stored| match stored {
            StoredMessage::Assistant(stored) => {
                stored.content == message.content
                    && stored.timestamp == message.timestamp
                    && stored.stop_reason == message.stop_reason
            }
            _ => false,
        })
    }

    /// The entry id of a persisted TOOL RESULT message (upstream
    /// `_findPersistedMessageEntryId`, used by the extension `turn_end`
    /// payload's `toolResultEntryIds`). `toolCallId` is unique per call;
    /// timestamp and tool name disambiguate a replay of the same id.
    pub fn find_persisted_tool_result_entry_id(
        &self,
        message: &pir_ai_types::ToolResultMessage,
    ) -> Option<String> {
        self.find_message_entry_id_where(|stored| match stored {
            StoredMessage::ToolResult(stored) => {
                stored.tool_call_id == message.tool_call_id
                    && stored.tool_name == message.tool_name
                    && stored.timestamp == message.timestamp
            }
            _ => false,
        })
    }

    /// The persisted entry ids of a completed turn, resolved over ONE
    /// branch-path walk plus ONE hash index (the extension `turn_end`
    /// payload's `messageEntryId` and `toolResultEntryIds`).
    ///
    /// Same match rules as [`Self::find_persisted_assistant_entry_id`] /
    /// [`Self::find_persisted_tool_result_entry_id`], but the path index is
    /// built once and every tool result is then an O(1) lookup: the former
    /// shape walked the whole path once PER RESULT, so a turn with N tool
    /// results over an M-entry branch paid O(N x M) comparisons while the
    /// caller held the session lock.
    ///
    /// The tool-result index is keyed by the exact tuple the match predicate
    /// compares (`toolCallId`, `toolName`, `timestamp`). Entries are inserted
    /// oldest-to-newest, so a later duplicate overwrites the earlier id —
    /// identical to the newest-first linear scan it replaces. Empty entry ids
    /// never enter the index (the old predicate rejected them too).
    pub fn find_persisted_turn_entry_ids(
        &self,
        message: &pir_ai_types::AssistantMessage,
        tool_results: &[pir_ai_types::ToolResultMessage],
    ) -> (Option<String>, Vec<String>) {
        note_turn_entry_lookup_path_build();
        let path = self.projected_branch_path(None);
        let message_entry_id = Self::find_message_entry_id_in(&path, |stored| match stored {
            StoredMessage::Assistant(stored) => {
                stored.content == message.content
                    && stored.timestamp == message.timestamp
                    && stored.stop_reason == message.stop_reason
            }
            _ => false,
        });
        if tool_results.is_empty() {
            return (message_entry_id, Vec::new());
        }
        let mut tool_result_index: HashMap<(&str, &str, u64), &str> =
            HashMap::with_capacity(path.len());
        for entry in &path {
            note_turn_entry_lookup_scan();
            let FileEntry::Message(message_entry) = *entry else {
                continue;
            };
            if message_entry.id.is_empty() {
                continue;
            }
            let StoredMessage::ToolResult(stored) = &message_entry.message else {
                continue;
            };
            // Path order is oldest -> newest; overwriting keeps the newest id
            // for a duplicate key, matching `find_message_entry_id_in`.
            tool_result_index.insert(
                (
                    stored.tool_call_id.as_str(),
                    stored.tool_name.as_str(),
                    stored.timestamp,
                ),
                message_entry.id.as_str(),
            );
        }
        let tool_result_entry_ids = tool_results
            .iter()
            .filter_map(|result| {
                tool_result_index
                    .get(&(
                        result.tool_call_id.as_str(),
                        result.tool_name.as_str(),
                        result.timestamp,
                    ))
                    .map(|id| (*id).to_owned())
            })
            .collect();
        (message_entry_id, tool_result_entry_ids)
    }

    /// Test seam (R1-L1-009): [`Self::find_persisted_turn_entry_ids`] plus the
    /// branch-path work it consumed on this thread
    /// (`(entries_visited, path_builds)`), so an integration test can prove a
    /// turn's lookup is O(path + results) rather than O(path x results) while
    /// still asserting the exact ids the real implementation returns.
    #[doc(hidden)]
    pub fn find_persisted_turn_entry_ids_for_test(
        &self,
        message: &pir_ai_types::AssistantMessage,
        tool_results: &[pir_ai_types::ToolResultMessage],
    ) -> (Option<String>, Vec<String>, usize, usize) {
        reset_turn_entry_lookup_scans();
        let (message_entry_id, tool_result_entry_ids) =
            self.find_persisted_turn_entry_ids(message, tool_results);
        let (entries_visited, path_builds) = turn_entry_lookup_scans();
        (
            message_entry_id,
            tool_result_entry_ids,
            entries_visited,
            path_builds,
        )
    }

    /// Append a message as child of the current leaf, then advance the leaf.
    /// Returns the entry id.
    ///
    /// Like upstream `appendMessage` (session-manager.ts:1198-1214),
    /// compaction-summary and branch-summary message payloads are REFUSED as
    /// message entries: those live as top-level `compaction` / `branch_summary`
    /// entries appended via [`Self::append_compaction`] /
    /// [`Self::branch_with_summary`] so they stay easy to find. pir's message
    /// union cannot express those roles, so the guard is a defensive no-op
    /// today, kept for parity with the upstream contract.
    pub fn append_message(&mut self, message: Message) -> crate::Result<String> {
        let stored = StoredMessage::from(message);
        if matches!(stored.role(), "compactionSummary" | "branchSummary") {
            anyhow::bail!(
                "compaction-summary/branch-summary messages must be appended via \
                 append_compaction/branch_with_summary, not as message entries"
            );
        }
        let entry = FileEntry::Message(MessageEntry {
            id: self.generate_id(),
            parent_id: self.leaf_id.clone(),
            timestamp: iso_from_ms(now_ms()),
            message: stored,
        });
        self.append_entry(entry)
    }

    /// Async append whose JSONL write runs on the blocking pool.
    ///
    /// [`Self::append_message`] is synchronous (the coding-agent and extension
    /// hosts call it under their own locks), so this is the async-facing seam
    /// for calls made from a Tokio task. The async mutex is acquired INSIDE
    /// the blocking closure (`blocking_lock`): the async caller never holds the
    /// storage lock while the OS write runs, and a slow disk cannot stall a
    /// runtime worker. Every append still goes through the same mutex, so file
    /// order, leaf order, error propagation, and the per-append rollback
    /// (`persist_entry`) are unchanged.
    pub async fn append_message_off_thread(
        session: &Arc<tokio::sync::Mutex<Self>>,
        message: Message,
    ) -> crate::Result<String> {
        let session = Arc::clone(session);
        tokio::task::spawn_blocking(move || -> crate::Result<String> {
            let mut session = session.blocking_lock();
            session.append_message(message)
        })
        .await
        .map_err(|error| anyhow::anyhow!("session append blocking task failed: {error}"))?
    }

    /// Batch form of [`Self::append_message_off_thread`]: every message is
    /// appended under ONE lock acquisition, in the order given, so a batch
    /// cannot interleave with another task's appends.
    pub async fn append_messages_off_thread(
        session: &Arc<tokio::sync::Mutex<Self>>,
        messages: Vec<Message>,
    ) -> crate::Result<Vec<String>> {
        if messages.is_empty() {
            return Ok(Vec::new());
        }
        let session = Arc::clone(session);
        tokio::task::spawn_blocking(move || -> crate::Result<Vec<String>> {
            let mut session = session.blocking_lock();
            let mut ids = Vec::with_capacity(messages.len());
            for message in messages {
                ids.push(session.append_message(message)?);
            }
            Ok(ids)
        })
        .await
        .map_err(|error| anyhow::anyhow!("session append blocking task failed: {error}"))?
    }

    /// Async form of [`Self::append_compaction_with_usage`].
    ///
    /// The method body builds the current system message from the WHOLE
    /// session projection and the first write of a new file fsyncs
    /// (`persist_entry` → `sync_all`); both are blocking work over a
    /// transcript-sized file. The async mutex is acquired INSIDE the blocking
    /// closure (`blocking_lock`), so the compaction append runs on the
    /// blocking pool and never parks a runtime worker while holding the
    /// session lock.
    pub async fn append_compaction_off_thread(
        session: &Arc<tokio::sync::Mutex<Self>>,
        args: CompactionAppendArgs,
    ) -> crate::Result<String> {
        let CompactionAppendArgs {
            summary,
            first_kept_entry_id,
            tokens_before,
            details,
            usage,
            from_hook,
        } = args;
        let session = Arc::clone(session);
        tokio::task::spawn_blocking(move || -> crate::Result<String> {
            let mut session = session.blocking_lock();
            session.append_compaction_with_usage(
                summary,
                first_kept_entry_id.as_deref(),
                tokens_before,
                details,
                usage,
                from_hook,
            )
        })
        .await
        .map_err(|error| {
            anyhow::anyhow!("session compaction append blocking task failed: {error}")
        })?
    }

    /// Append a `!` command record as an upstream `bashExecution` message
    /// entry (upstream `recordBashResult` → `sessionManager.appendMessage`).
    ///
    /// Unlike [`Self::append_message`] this writes the coding-agent-only
    /// `bashExecution` role directly, so a pi session reads it back verbatim
    /// instead of losing it to `unparsed_raw_lines`.
    pub fn append_bash_execution(
        &mut self,
        record: BashExecutionRecord<'_>,
    ) -> crate::Result<String> {
        let BashExecutionRecord {
            command,
            output,
            exit_code,
            cancelled,
            truncated,
            full_output_path,
            full_output_error,
            exclude_from_context,
            timestamp,
        } = record;
        let entry = FileEntry::Message(MessageEntry {
            id: self.generate_id(),
            parent_id: self.leaf_id.clone(),
            timestamp: iso_from_ms(timestamp),
            message: StoredMessage::BashExecution(StoredBashExecutionMessage {
                role: crate::session_manager::types::BashExecutionRole::BashExecution,
                command: command.to_owned(),
                output: output.to_owned(),
                exit_code,
                cancelled,
                truncated,
                full_output_path: full_output_path.map(str::to_owned),
                full_output_error: full_output_error.map(str::to_owned),
                timestamp,
                exclude_from_context: Some(exclude_from_context).filter(|excluded| *excluded),
            }),
        });
        self.append_entry(entry)
    }

    /// Append a thinking level change; returns the entry id.
    pub fn append_thinking_level_change(&mut self, thinking_level: &str) -> crate::Result<String> {
        let entry = FileEntry::ThinkingLevelChange(ThinkingLevelChangeEntry {
            id: self.generate_id(),
            parent_id: self.leaf_id.clone(),
            timestamp: iso_from_ms(now_ms()),
            thinking_level: thinking_level.to_owned(),
        });
        self.append_entry(entry)
    }

    /// Append a model change; returns the entry id.
    pub fn append_model_change(&mut self, provider: &str, model_id: &str) -> crate::Result<String> {
        let entry = FileEntry::ModelChange(ModelChangeEntry {
            id: self.generate_id(),
            parent_id: self.leaf_id.clone(),
            timestamp: iso_from_ms(now_ms()),
            provider: provider.to_owned(),
            model_id: model_id.to_owned(),
        });
        self.append_entry(entry)
    }

    /// Record a NEW session's startup state exactly like upstream
    /// `createAgentSession` (sdk.ts:437-450): a `model_change` root followed
    /// by a `thinking_level_change` child, before the first message — the
    /// leading rows a pi-written transcript carries.
    ///
    /// The gate mirrors upstream's `hasExistingSession`
    /// (`buildSessionContext().messages.length > 0`): a transcript that
    /// already carries a context-contributing entry (message, compaction,
    /// branch summary, custom message) is left untouched, as is one that
    /// already records either row. Nothing reaches disk here: the JSONL file
    /// is still created lazily at the first conversation message (upstream
    /// `_hasConversation`), so the rows are flushed as the file's leading
    /// entries when the first turn lands and opening/closing a session
    /// without chatting leaves no file behind.
    ///
    /// Returns `true` when the two rows were appended.
    pub fn append_startup_state(
        &mut self,
        provider: &str,
        model_id: &str,
        thinking_level: &str,
    ) -> crate::Result<bool> {
        let mut fresh = !self.is_paged();
        for entry in &self.file_entries {
            match &**entry {
                // State/meta entries alone still describe a new session.
                FileEntry::Session(_)
                | FileEntry::SessionInfo(_)
                | FileEntry::Label(_)
                | FileEntry::Usage(_) => {}
                // Already recorded (a second call, or a transcript that
                // carries the rows without messages).
                FileEntry::ModelChange(_) | FileEntry::ThinkingLevelChange(_) => {
                    return Ok(false);
                }
                // Anything context-contributing means this is an existing
                // session.
                _ => {
                    fresh = false;
                    break;
                }
            }
        }
        if !fresh {
            return Ok(false);
        }
        // M35: the pair is one startup state. When the second append fails the
        // first must not survive as a lone `model_change` root — a later open
        // would read it as "the startup rows are already recorded", and the
        // transcript would permanently lack its thinking-level row. Roll the
        // first append (persisted line included) back on failure.
        //
        // The rollback anchors on the file's length BEFORE the pair. The
        // cached `append_len` is not sufficient on its own: a manager that
        // just opened/rewrote the file may hold a stale counter (the seam
        // shows this — `append_len` was 0 for a header already on disk), and
        // truncating to it would delete the header. So the anchor is the
        // larger of the counter and the live file size, read BEFORE the first
        // append and then reduced by that row's own line length (measured the
        // same way `persist_entry` accounts for it).
        let previous_leaf = self.leaf_id.clone();
        let previous_entry_count = self.file_entries.len();
        let on_disk_len = self
            .session_file
            .as_ref()
            .and_then(|path| std::fs::metadata(path).ok())
            .map(|metadata| metadata.len())
            .unwrap_or(0);
        let previous_append_len = self.append_len.max(on_disk_len);
        let model_id_row = self.append_model_change(provider, model_id)?;
        if let Err(error) = self.append_thinking_level_change(thinking_level) {
            // The anchor IS the pre-pair file length: the second append's own
            // failure path already cut its partial line back to
            // `anchor + first_row`, so truncating to `anchor` removes exactly
            // the first row and nothing else.
            self.rollback_startup_row(
                &model_id_row,
                previous_leaf,
                previous_entry_count,
                previous_append_len,
            );
            return Err(error);
        }
        Ok(true)
    }

    /// Undo the first startup row of a failed [`Self::append_startup_state`]
    /// pair (M35): memory state returns to the pre-append shape and the
    /// persisted line is truncated away, so the next attempt sees a fresh
    /// session again. Best-effort on the file side — a truncation failure is
    /// diagnosed rather than replacing the original append error.
    fn rollback_startup_row(
        &mut self,
        entry_id: &str,
        previous_leaf: Option<String>,
        previous_entry_count: usize,
        previous_append_len: u64,
    ) {
        self.by_id.remove(entry_id);
        self.entry_positions.remove(entry_id);
        if self.file_entries.len() > previous_entry_count {
            self.file_entries.truncate(previous_entry_count);
        }
        // The removed row was last, so a surviving id can never be at or past
        // the truncated position; rebuilding keeps the index consistent with
        // the shortened list regardless of which invariants the caller broke.
        self.entry_positions.clear();
        for (position, entry) in self.file_entries.iter().enumerate() {
            self.entry_positions
                .insert(entry.entry_id().to_owned(), position);
        }
        self.leaf_id = previous_leaf;
        self.truncate_to_recorded_length(previous_append_len);
    }

    /// Cut the transcript back to a recorded length after its last row's
    /// memory state was undone (M35's file half).
    ///
    /// `previous_len` is the `append_len` from before the row was written, so
    /// this truncates exactly that row's line. A manager that has not created
    /// its file yet has nothing to cut.
    fn truncate_to_recorded_length(&mut self, previous_len: u64) {
        if !self.flushed {
            return;
        }
        let Some(path) = self.session_file.clone() else {
            return;
        };
        // A cached handle that no longer names this path (external replace)
        // must not be truncated: it would cut the WRONG file.
        let truncated = self
            .append_file
            .as_mut()
            .is_some_and(|file| file.set_len(previous_len).is_ok());
        let truncated = truncated
            || std::fs::OpenOptions::new()
                .write(true)
                .open(&path)
                .and_then(|file| file.set_len(previous_len))
                .is_ok();
        if !truncated {
            tracing::warn!(
                path = %path.display(),
                previous_len,
                "could not truncate the orphaned startup entry line; the next open \
                 will still see it"
            );
        }
        // Drop the cached handle: the Windows handle position sits past the
        // new end, and reopening re-reads the real length.
        self.append_file = None;
        self.append_len = previous_len;
        self.append_identity = None;
    }

    /// Whether the transcript records a system message entry.
    ///
    /// This is the writer's gate for the initial system declaration row: pi
    /// seeds the initial system message only when the transcript does not
    /// already start with one (`agent.ts:86`), so a resumed session keeps its
    /// own declaration instead of receiving a second one.
    ///
    /// A PAGED manager reports `true` without scanning: a paged session
    /// always carries history in its skipped prefix, so it is never a fresh
    /// transcript.
    pub fn has_system_message(&self) -> bool {
        if self.is_paged() {
            return true;
        }
        self.file_entries.iter().any(|entry| {
            matches!(
                &**entry,
                FileEntry::Message(message)
                    if matches!(&message.message, StoredMessage::System(_))
            )
        })
    }

    /// Append the initial system declaration row in pi's exact shape
    /// (upstream `createInitialSystemMessage` merged with
    /// `declareToolChanges`): `{role:"system", content, sections, toolsAdded,
    /// toolsRemoved, timestamp}`, parented on the current leaf.
    ///
    /// `sections`/`tools_added`/`tools_removed` arrive as already-serialized
    /// JSON so the stored object keeps the caller's key order (the typed
    /// `Message` round-trip sorts the section map); `skip_serializing_if`
    /// omits the absent ones exactly like upstream's `JSON.stringify`.
    /// `timestamp` is the caller's message timestamp, reused for the entry so
    /// an in-memory twin of the row compares equal to the projection.
    pub fn append_system_declaration(
        &mut self,
        content: &str,
        sections: Option<serde_json::Value>,
        tools_added: Option<serde_json::Value>,
        tools_removed: Option<serde_json::Value>,
        timestamp: u64,
    ) -> crate::Result<String> {
        let entry = FileEntry::Message(MessageEntry {
            id: self.generate_id(),
            parent_id: self.leaf_id.clone(),
            timestamp: iso_from_ms(timestamp),
            message: StoredMessage::System(StoredSystemMessage {
                role: types::SystemRole::System,
                content: content.to_owned(),
                sections,
                tools_added: tools_added.map(Arc::new),
                tools_removed,
                timestamp,
            }),
        });
        self.append_entry(entry)
    }

    /// Append model-attributed usage that does not participate in LLM context
    /// (upstream `appendUsage`; `kind` includes `"cache_warm"`).
    pub fn append_usage(
        &mut self,
        kind: &str,
        provider: &str,
        model: &str,
        usage: Usage,
        note: Option<&str>,
    ) -> crate::Result<String> {
        let entry = FileEntry::Usage(UsageEntry {
            id: self.generate_id(),
            parent_id: self.leaf_id.clone(),
            timestamp: iso_from_ms(now_ms()),
            kind: kind.to_owned(),
            provider: provider.to_owned(),
            model: model.to_owned(),
            usage,
            note: note.map(str::to_owned),
        });
        self.append_entry(entry)
    }

    /// Append a compaction summary as child of the current leaf, then advance
    /// the leaf (upstream `appendCompaction(summary, firstKeptEntryId,
    /// tokensBefore, details)`); `usage`/`fromHook` default to `None`/`false`.
    /// `first_kept_entry_id: None` means SELF-RETAINING — the compaction
    /// entry's own id is stored, so the retained range is empty and everything
    /// after the entry replays. The current system message of the leaf-path
    /// entries (if any) is stored as the entry's `systemMessage`. Returns the
    /// entry id.
    pub fn append_compaction(
        &mut self,
        summary: impl Into<String>,
        first_kept_entry_id: Option<&str>,
        tokens_before: u64,
        details: Option<serde_json::Value>,
    ) -> crate::Result<String> {
        self.append_compaction_with_usage(
            summary,
            first_kept_entry_id,
            tokens_before,
            details,
            None,
            false,
        )
    }

    /// [`Self::append_compaction`] with the upstream `fromHook` and `usage`
    /// parameters (upstream `appendCompaction(..., fromHook, usage)`):
    /// `usage` carries the summarizer call's usage, `from_hook` marks
    /// extension-generated compactions (it gates file-op carry-over in the
    /// next compaction's preparation).
    ///
    /// `from_hook` is RECORDED as given, `true` or `false`: pi's only
    /// `appendCompaction` call sites always pass the boolean
    /// (`agent-session.ts:2911/3237` pass `fromExtension`, initialized
    /// `false`), so a pi-written compaction row always carries
    /// `"fromHook"` — `false` for pi-generated (fixture
    /// `s-…/CB-pi-compacted.jsonl` rows 8/10). Files that genuinely lack the
    /// field (older writers) still read as `None` and are carried verbatim by
    /// rewrites; `None` no longer means "pi-generated".
    pub fn append_compaction_with_usage(
        &mut self,
        summary: impl Into<String>,
        first_kept_entry_id: Option<&str>,
        tokens_before: u64,
        details: Option<serde_json::Value>,
        usage: Option<Usage>,
        from_hook: bool,
    ) -> crate::Result<String> {
        let timestamp = iso_from_ms(now_ms());
        let id = self.generate_id();
        // Walk only the leaf path's SYSTEM contributions: the compaction entry
        // stores the replayed prompt/sections/tool loadout, and the projection
        // materialization that used to provide them cloned the whole
        // conversation at every compaction (see
        // `projection::current_system_message_from_entries`).
        let system_message = projection::current_system_message_from_entries(
            &self.file_entries,
            self.leaf_id.as_deref(),
            !self.is_paged(),
        )
        .map(|system| StoredSystemMessage {
            timestamp: ms_from_iso(&timestamp).unwrap_or(now_ms()),
            ..system
        });
        let entry = FileEntry::Compaction(CompactionEntry {
            id: id.clone(),
            parent_id: self.leaf_id.clone(),
            timestamp,
            summary: summary.into(),
            first_kept_entry_id: first_kept_entry_id
                .map(str::to_owned)
                .unwrap_or_else(|| id.clone()),
            tokens_before,
            details,
            first_kept_entry_index: None,
            usage,
            // pi's writer always passes the boolean (`fromExtension`,
            // agent-session.ts:2911/3237), so an app-written row always
            // carries `fromHook` — `false` for pi-generated.
            from_hook: Some(from_hook),
            system_message,
        });
        self.append_entry(entry)
    }

    /// Start a new branch from an earlier entry AND append a branch_summary
    /// entry capturing the abandoned path's context (upstream
    /// `branchWithSummary`). `entry_id: None` resets the leaf like
    /// [`Self::reset_leaf`]. Returns the branch-summary entry id.
    pub fn branch_with_summary(
        &mut self,
        entry_id: Option<&str>,
        summary: impl Into<String>,
        details: Option<serde_json::Value>,
        from_hook: Option<bool>,
        usage: Option<Usage>,
    ) -> crate::Result<String> {
        if let Some(entry_id) = entry_id {
            if !self.by_id.contains_key(entry_id) {
                anyhow::bail!("Entry {entry_id} not found");
            }
        }
        let from_id = self.leaf_id.clone().unwrap_or_else(|| "root".to_owned());
        // Append first: `append_entry` advances the leaf only after the write
        // succeeds, so a failed persistence leaves the prior leaf intact.
        let entry = FileEntry::BranchSummary(BranchSummaryEntry {
            id: self.generate_id(),
            parent_id: entry_id.map(str::to_owned),
            timestamp: iso_from_ms(now_ms()),
            from_id,
            summary: summary.into(),
            details,
            usage,
            from_hook,
        });
        self.append_entry(entry)
    }

    /// Append a custom entry (for extensions); returns the entry id.
    pub fn append_custom_entry(
        &mut self,
        custom_type: &str,
        data: Option<serde_json::Value>,
    ) -> crate::Result<String> {
        let entry = FileEntry::Custom(CustomEntry {
            custom_type: custom_type.to_owned(),
            data,
            id: self.generate_id(),
            parent_id: self.leaf_id.clone(),
            timestamp: iso_from_ms(now_ms()),
        });
        self.append_entry(entry)
    }

    /// Append a session info entry (display name); returns the entry id.
    pub fn append_session_info(&mut self, name: &str) -> crate::Result<String> {
        // Upstream `name.replace(/[\r\n]+/g, " ").trim()` (session-manager.ts:
        // 1305): each RUN of carriage returns / newlines collapses to ONE
        // space (the previous per-character mapping turned an N-character run
        // into N spaces).
        let mut collapsed = String::with_capacity(name.len());
        let mut in_newline_run = false;
        for c in name.chars() {
            if c == '\r' || c == '\n' {
                if !in_newline_run {
                    collapsed.push(' ');
                }
                in_newline_run = true;
            } else {
                collapsed.push(c);
                in_newline_run = false;
            }
        }
        let sanitized = collapsed.trim().to_owned();
        let entry = FileEntry::SessionInfo(SessionInfoEntry {
            id: self.generate_id(),
            parent_id: self.leaf_id.clone(),
            timestamp: iso_from_ms(now_ms()),
            name: Some(sanitized),
        });
        self.append_entry(entry)
    }

    /// Append a custom message entry that participates in LLM context
    /// (upstream `appendCustomMessageEntry`); returns the entry id.
    pub fn append_custom_message_entry(
        &mut self,
        custom_type: &str,
        content: serde_json::Value,
        display: bool,
        details: Option<serde_json::Value>,
    ) -> crate::Result<String> {
        let entry = FileEntry::CustomMessage(CustomMessageEntry {
            custom_type: custom_type.to_owned(),
            content,
            display,
            details,
            id: self.generate_id(),
            parent_id: self.leaf_id.clone(),
            timestamp: iso_from_ms(now_ms()),
        });
        self.append_entry(entry)
    }

    /// Append a branch-local edit to an earlier model-visible entry (upstream
    /// `appendContextEdit`): `replacement: None` omits the target from
    /// context, `{content}` replaces only its content. String replacements on
    /// assistant/toolResult targets are normalized to a text block. Returns
    /// the entry id.
    pub fn append_context_edit(
        &mut self,
        target_id: &str,
        replacement: Option<serde_json::Value>,
    ) -> crate::Result<String> {
        let target = self
            .by_id
            .get(target_id)
            .map(|entry| FileEntry::clone(entry))
            .ok_or_else(|| anyhow::anyhow!("Entry {target_id} not found"))?;
        let branch = self.branch_entries(None)?;
        if !branch.iter().any(|entry| entry.id() == Some(target_id)) {
            anyhow::bail!("Entry {target_id} is not on the active branch");
        }
        let editable_role = match &target {
            FileEntry::Message(inner) => match inner.message.role() {
                "user" | "assistant" | "toolResult" => Some(inner.message.role().to_owned()),
                _ => None,
            },
            FileEntry::CustomMessage(_) => Some("custom".to_owned()),
            _ => None,
        };
        let Some(target_role) = editable_role else {
            anyhow::bail!("Entry {target_id} does not contribute editable model content");
        };
        let content_is_string = replacement.as_ref().is_some_and(|value| value.is_string());
        if replacement.is_some()
            && replacement
                .as_ref()
                .is_some_and(|value| !value.is_string() && !value.is_array())
        {
            anyhow::bail!("Context edit replacement must be null or contain string/array content");
        }
        // Upstream normalizes string replacements to [{type:"text",...}] ONLY
        // for assistant/toolResult targets; user and custom_message targets
        // keep the raw string content ({content: "str"}).
        let normalized = match (&replacement, target_role.as_str()) {
            (Some(value), role)
                if content_is_string && (role == "assistant" || role == "toolResult") =>
            {
                Some(serde_json::json!({
                    "content": [{
                        "type": "text",
                        "text": value.as_str().unwrap_or_default(),
                    }]
                }))
            }
            (Some(value), _) => Some(serde_json::json!({ "content": value })),
            (None, _) => None,
        };
        let replacement = normalized
            .map(serde_json::from_value::<ContextEditReplacement>)
            .transpose()
            .map_err(|error| anyhow::anyhow!("invalid context edit replacement: {error}"))?;
        let entry = FileEntry::ContextEdit(ContextEditEntry {
            id: self.generate_id(),
            parent_id: self.leaf_id.clone(),
            timestamp: iso_from_ms(now_ms()),
            target_id: target_id.to_owned(),
            replacement,
        });
        self.append_entry(entry)
    }

    /// Append a label change on an entry (upstream `appendLabelChange`);
    /// `None` clears the label. An empty string is serialized as
    /// `label: ""` (upstream writes it) and clears the label like any falsy
    /// value. Returns the entry id.
    pub fn set_label(&mut self, target_id: &str, label: Option<&str>) -> crate::Result<String> {
        if !self.by_id.contains_key(target_id) {
            anyhow::bail!("Entry {target_id} not found");
        }
        let entry = FileEntry::Label(LabelEntry {
            id: self.generate_id(),
            parent_id: self.leaf_id.clone(),
            timestamp: iso_from_ms(now_ms()),
            target_id: target_id.to_owned(),
            label: label.map(str::to_owned),
        });
        self.append_entry(entry)
    }

    /// Get the label for an entry, if any.
    ///
    /// PAGED managers ([`Self::open_paged`]): `labels_by_id` is rebuilt by
    /// `build_index` from the resident `file_entries` only, so a label
    /// change stored in the skipped prefix is invisible here (a RESIDENT label
    /// entry can still label a prefix entry, and is returned). Whole-session
    /// label consumers must [`Self::widen_to_full`] first;
    /// [`Self::for_each_tree_row`] resolves prefix-entry labels from its
    /// streamed metadata without widening.
    pub fn get_label(&self, entry_id: &str) -> Option<String> {
        self.labels_by_id.get(entry_id).cloned()
    }

    /// The timestamp of an entry's latest label change, if any.
    ///
    /// PAGED managers: the same resident-window boundary as [`Self::get_label`]
    /// (`build_index` rebuilds the map from the resident entries only).
    pub fn label_timestamp_for(&self, entry_id: &str) -> Option<String> {
        self.label_timestamps_by_id.get(entry_id).cloned()
    }

    /// Append a session name change (upstream `appendSessionInfo`) and return
    /// the entry id.
    pub fn set_session_name(&mut self, name: Option<&str>) -> crate::Result<String> {
        match name {
            Some(name) => self.append_session_info(name),
            None => {
                // Explicit clear: a session_info entry with an empty name
                // (upstream `appendSessionInfo("")` serializes `name: ""`).
                let entry = FileEntry::SessionInfo(SessionInfoEntry {
                    id: self.generate_id(),
                    parent_id: self.leaf_id.clone(),
                    timestamp: iso_from_ms(now_ms()),
                    name: Some(String::new()),
                });
                self.append_entry(entry)
            }
        }
    }

    /// The current session name from the latest `session_info` entry, if any
    /// (upstream `getSessionName`; empty names clear the title).
    pub fn session_name(&self) -> Option<String> {
        for entry in self.file_entries.iter().rev() {
            if let FileEntry::SessionInfo(info) = entry.as_ref() {
                return info
                    .name
                    .as_ref()
                    .map(|name| name.trim().to_owned())
                    .filter(|name| !name.is_empty());
            }
        }
        None
    }

    /// Generate a unique 8-hex entry id (upstream `generateId`).
    fn generate_id(&self) -> String {
        for _ in 0..100 {
            let id = new_entry_id();
            if !self.by_id.contains_key(&id) {
                return id;
            }
        }
        // Fallback to a full UUID on (impossible) collisions.
        uuid::Uuid::new_v4().to_string()
    }

    // ------------------------------------------------------------------
    // Branching
    // ------------------------------------------------------------------

    /// Start a new branch from an earlier entry: moves the leaf pointer; the
    /// next append becomes a child of that entry (upstream `branch`).
    pub fn branch(&mut self, branch_from_id: &str) -> crate::Result<()> {
        if !self.by_id.contains_key(branch_from_id) {
            anyhow::bail!("Entry {branch_from_id} not found");
        }
        self.leaf_id = Some(branch_from_id.to_owned());
        Ok(())
    }

    /// Reset the leaf pointer to `None`; the next append creates a new root
    /// (upstream `resetLeaf`).
    pub fn reset_leaf(&mut self) {
        self.leaf_id = None;
    }

    /// Create a new session file containing only the path from root to the
    /// specified leaf (upstream `createBranchedSession`): labels are removed
    /// from the path and re-appended at the end, compaction cut points are
    /// remapped (self-retaining compactions keep their own id), and the new
    /// header points at the previous session via `parentSession`.
    pub fn create_branched_session(&mut self, leaf_id: &str) -> crate::Result<Option<PathBuf>> {
        // A paged manager's `branch_entries` walks the RESIDENT WINDOW only
        // (the window's oldest parent is not in the index), so the "path" it
        // would copy is a truncated transcript, not the session. Refuse before
        // touching `file_entries`/`session_id`/`session_file`: the old bail at
        // the final `rewrite_file` fired AFTER those were replaced (the
        // manager was left pointing at a never-written file), and a branch
        // whose truncated path held no user/assistant message never reached
        // the guard at all and returned `Ok` on the truncated history.
        self.reject_paged_rewrite()?;
        let previous_session_file = self.session_file.clone();
        let path = self.branch_entries(Some(leaf_id))?;
        if path.is_empty() {
            anyhow::bail!("Entry {leaf_id} not found");
        }

        // Filter out label entries; re-chain the retained path and remember
        // the replacements for cut-point remapping.
        let mut path_without_labels: Vec<FileEntry> = Vec::new();
        let mut replacement_by_label_id: BTreeMap<String, String> = BTreeMap::new();
        let mut pending_label_ids: Vec<String> = Vec::new();
        let mut path_parent_id: Option<String> = None;
        for entry in path {
            if let FileEntry::Label(label) = &entry {
                pending_label_ids.push(label.id.clone());
                continue;
            }
            let entry_id = entry.entry_id().to_owned();
            for label_id in pending_label_ids.drain(..) {
                replacement_by_label_id.insert(label_id, entry_id.clone());
            }
            let mut entry = entry;
            if let FileEntry::Compaction(compaction) = &mut entry {
                compaction.parent_id = path_parent_id.clone();
                // Preserve a self-retaining compaction instead of remapping.
                if compaction.first_kept_entry_id != compaction.id {
                    if let Some(replacement) =
                        replacement_by_label_id.get(&compaction.first_kept_entry_id)
                    {
                        compaction.first_kept_entry_id = replacement.clone();
                    }
                }
            } else {
                set_parent_id(&mut entry, path_parent_id.clone());
            }
            path_parent_id = Some(entry_id);
            path_without_labels.push(entry);
        }

        let new_session_id = new_session_id();
        let timestamp = iso_from_ms(now_ms());
        let file_timestamp = timestamp.replace([':', '.'], "-");
        let new_session_file = self
            .session_dir
            .join(format!("{file_timestamp}_{new_session_id}.jsonl"));
        let mut header = SessionHeader::new(new_session_id.clone(), self.cwd.clone(), timestamp);
        header.parent_session = if self.persist {
            previous_session_file.map(|path| path.to_string_lossy().into_owned())
        } else {
            None
        };

        // Collect labels for entries in the path.
        let mut path_entry_ids: std::collections::HashSet<String> = path_without_labels
            .iter()
            .map(|entry| entry.entry_id().to_owned())
            .collect();
        let mut labels_to_write: Vec<(String, String, String)> = Vec::new();
        for (target_id, label) in &self.labels_by_id {
            if path_entry_ids.contains(target_id) {
                let timestamp = self
                    .label_timestamps_by_id
                    .get(target_id)
                    .cloned()
                    .unwrap_or_else(|| iso_from_ms(now_ms()));
                labels_to_write.push((target_id.clone(), label.clone(), timestamp));
            }
        }

        // Label entries re-appended as children of the retained path.
        let mut parent_id = path_without_labels
            .last()
            .map(|entry| entry.entry_id().to_owned());
        let mut label_entries = Vec::new();
        for (target_id, label, label_timestamp) in labels_to_write {
            let id = loop {
                let candidate = new_entry_id();
                if !path_entry_ids.contains(&candidate) {
                    break candidate;
                }
            };
            path_entry_ids.insert(id.clone());
            let entry = FileEntry::Label(LabelEntry {
                id,
                parent_id: parent_id.clone(),
                timestamp: label_timestamp,
                target_id,
                label: Some(label),
            });
            parent_id = Some(entry.entry_id().to_owned());
            label_entries.push(entry);
        }

        let old_session_id = self.session_id.clone();
        let old_session_file = self.session_file.clone();
        let old_file_entries = std::mem::take(&mut self.file_entries);
        let old_append_file = self.append_file.take();
        let old_append_len = self.append_len;
        let old_append_identity = self.append_identity;
        let old_flushed = self.flushed;
        let old_leaf = self.leaf_id.clone();

        self.file_entries = Vec::with_capacity(1 + path_without_labels.len() + label_entries.len());
        self.file_entries.push(Arc::new(FileEntry::Session(header)));
        self.file_entries
            .extend(path_without_labels.drain(..).map(Arc::new));
        self.file_entries
            .extend(label_entries.drain(..).map(Arc::new));
        self.session_id = new_session_id;
        self.session_file = if self.persist {
            Some(new_session_file.clone())
        } else {
            None
        };
        // The branched file is a different file: never write through the
        // source session's cached handle, and move the writer lock with the
        // manager. Without this refresh the manager would keep the SOURCE
        // lock while the new branch file stayed unprotected.
        self.clear_append_handle();
        self.refresh_writer_lock();
        // The branch has its own random id/file; a claim attached to the
        // source session id no longer applies to this manager.
        self.create_lock = None;
        self.build_index();

        // A branch is immediately addressable by its caller (the TUI opens the
        // returned path), so persist it even when the retained path has no
        // conversation. On any write failure restore every live field before
        // returning: callers must never observe a half-switched manager.
        if self.persist {
            if let Err(error) = self.rewrite_file() {
                self.session_id = old_session_id;
                self.session_file = old_session_file;
                self.file_entries = old_file_entries;
                self.append_file = old_append_file;
                self.append_len = old_append_len;
                self.append_identity = old_append_identity;
                self.flushed = old_flushed;
                self.refresh_writer_lock();
                self.build_index();
                self.leaf_id = old_leaf;
                return Err(error);
            }
            self.flushed = true;
        } else {
            self.flushed = false;
        }
        Ok(if self.persist {
            Some(new_session_file)
        } else {
            None
        })
    }

    // ------------------------------------------------------------------
    // Context
    // ------------------------------------------------------------------

    /// Build the session context (what gets sent to the LLM) from the
    /// canonical projection.
    ///
    /// INVARIANT (borrowed projection): the projection walks the live
    /// `Arc<FileEntry>` list directly. [`Self::entries`] is for callers that
    /// need an owned snapshot; using it here deep-cloned the whole session
    /// (every stored tool result) into a temporary that the projection then
    /// copied again.
    pub fn build_context_entries(&self) -> crate::Result<Vec<Message>> {
        Ok(projection::build_session_messages_indexed(
            &self.file_entries,
            self.leaf_id.as_deref(),
            !self.is_paged(),
            Some(&self.entry_positions),
        ))
    }

    /// [`Self::build_session_projection`]'s message aggregate without the
    /// per-entry provenance metadata (`Vec<ProjectedSessionEntry>`): the
    /// whole-history readers (`AgentSession::transcript`, continuation
    /// rebuilds, cache-warm snapshots) only need the messages, so they skip
    /// the one `Arc` bump + `Range` per retained entry. Same walk, same
    /// retention/context-edit rules; the returned `Vec<Message>` is the same
    /// single materialization the projection would carry.
    pub fn build_session_messages(&self) -> Vec<Message> {
        projection::build_session_messages_indexed(
            &self.file_entries,
            self.leaf_id.as_deref(),
            !self.is_paged(),
            Some(&self.entry_positions),
        )
    }

    /// [`Self::build_context_entries`] aligned with the session entry ids
    /// each message came from (`Some(id)` for message entries, `None` for
    /// summaries, system replays, and custom messages).
    pub fn build_context_entries_with_ids(&self) -> crate::Result<Vec<(Option<String>, Message)>> {
        let projection = self.build_session_projection()?;
        Ok(projection
            .entries
            .iter()
            .flat_map(|entry| {
                let id = match entry.source_entry.as_ref() {
                    FileEntry::Message(inner) => Some(inner.id.clone()),
                    _ => None,
                };
                entry
                    .messages_in(&projection.messages)
                    .iter()
                    .map(move |message| (id.clone(), message.clone()))
            })
            .collect())
    }

    /// Per-entry projection metadata WITHOUT the messages
    /// ([`projection::build_projection_entry_meta`]): the compaction hooks run
    /// their trigger check and cut-point selection off this plus the live
    /// context's own message slices, so a transcript-sized session never pays
    /// a second copy of the conversation to decide whether to compact.
    pub fn projection_entry_meta(&self) -> Vec<crate::projection_types::ProjectionEntryMeta> {
        projection::build_projection_entry_meta_indexed(
            &self.file_entries,
            self.leaf_id.as_deref(),
            !self.is_paged(),
            Some(&self.entry_positions),
        )
    }

    /// Cheap re-derivation of [`Self::build_session_messages`]'s length over
    /// the live leaf path, sharing this manager's persistent position index
    /// (the prompt loop's per-prompt append-only fast path).
    pub fn projected_message_count_for_leaf(&self, leaf_id: Option<&str>) -> usize {
        projection::projected_message_count_for_leaf(
            &self.file_entries,
            leaf_id,
            !self.is_paged(),
            Some(&self.entry_positions),
        )
    }

    /// Whether the `from_leaf → to_leaf` delta is a pure append (see
    /// [`projection::path_delta_is_append_only`]) over the persistent index.
    pub fn path_delta_is_append_only(
        &self,
        from_leaf: Option<&str>,
        to_leaf: Option<&str>,
    ) -> bool {
        projection::path_delta_is_append_only(
            &self.file_entries,
            from_leaf,
            to_leaf,
            !self.is_paged(),
            Some(&self.entry_positions),
        )
    }

    /// The text of the last assistant message on the live context path,
    /// computed from the retained entries WITHOUT materializing the
    /// conversation (see [`projection::last_assistant_text_from_entries`]).
    /// The RPC `get_last_assistant_text` / state handlers call this on every
    /// poll; a transcript-sized projection per poll would be pure duplication.
    pub fn last_assistant_text(&self) -> Option<String> {
        projection::last_assistant_text_from_entries_indexed(
            &self.file_entries,
            self.leaf_id.as_deref(),
            !self.is_paged(),
            Some(&self.entry_positions),
        )
    }

    /// Borrowed metadata of the leaf path ([`algorithm::PathEntryMeta`]): the
    /// ids and the two entry kinds the projected-context estimate and the
    /// "newest entry is a compaction" short-circuit read. The full
    /// [`Self::branch_entries`] view (a deep copy of every entry on the path)
    /// is only needed when a caller hands the branch to an extension.
    pub fn branch_path_meta(
        &self,
        from_id: Option<&str>,
    ) -> Vec<crate::projection_types::PathEntryMeta> {
        self.projected_branch_path(from_id)
            .into_iter()
            .map(|entry| crate::projection_types::PathEntryMeta {
                id: entry.id().map(str::to_owned),
                is_compaction: matches!(entry, FileEntry::Compaction(_)),
                is_context_edit: matches!(entry, FileEntry::ContextEdit(_)),
            })
            .collect()
    }

    /// [`Self::branch_path_meta`] over SHARED entry handles
    /// ([`algorithm::PathEntryShared`]): the same walk, the same ids and the
    /// same two flags, but each path member keeps the manager's
    /// `Arc<FileEntry>` — a refcount bump instead of an id `String` clone per
    /// entry.
    ///
    /// This is the branch snapshot the per-prompt compaction gate and the
    /// run's threshold hook hold (`AgentSession::project_session_with_cache`
    /// → `ProjectionSnapshot`), and what `context_usage` walks; callers that
    /// need the owned-id shape (tests, the paged/print hosts, the
    /// start-or-resume snapshot in `agent_session::prompt_loop`) keep using
    /// [`Self::branch_path_meta`].
    pub fn branch_path_shared(
        &self,
        from_id: Option<&str>,
    ) -> Vec<crate::projection_types::PathEntryShared> {
        let leaf = from_id.or(self.leaf_id.as_deref());
        projection::build_session_path_shared(
            &self.file_entries,
            leaf,
            !self.is_paged(),
            Some(&self.entry_positions),
        )
        .into_iter()
        .map(crate::projection_types::PathEntryShared)
        .collect()
    }

    /// Build the full projection (upstream `buildSessionProjection`).
    ///
    /// "Full" describes the projection over its INPUT, the resident
    /// `file_entries` list. PAGED managers ([`Self::open_paged`]): that list is
    /// the RESIDENT TAIL WINDOW, so the projected messages (and the context /
    /// compaction views built from them) stop at the page start. Check
    /// [`Self::is_paged`]; a whole-session caller must [`Self::widen_to_full`]
    /// first ([`Self::for_each_prefix_entry`] streams entries without parent
    /// links, so it cannot rebuild this projection). The same resident list
    /// backs [`Self::build_context_entries`] /
    /// [`Self::build_context_entries_with_ids`] and the extension
    /// `ctx.sessionManager` snapshot's projection
    /// (`agent_session/session_ctx.rs`).
    ///
    /// Always exactly one `source_entry` clone per retained entry plus the
    /// `messages` aggregate: this used to start from [`Self::entries`]'s
    /// whole-session deep clone and paid two further copies of the retained
    /// range inside the projection.
    pub fn build_session_projection(&self) -> crate::Result<SessionProjection> {
        self.projection_builds.fetch_add(1, Ordering::Relaxed);
        Ok(projection::build_session_projection_indexed(
            &self.file_entries,
            self.leaf_id.as_deref(),
            !self.is_paged(),
            Some(&self.entry_positions),
        ))
    }

    /// Walk the current projection's entries without materializing the
    /// aggregate `Vec<Message>` (the settle boundary's `contextEntries`).
    pub fn for_each_projection_entry(
        &self,
        visit: &mut impl FnMut(&FileEntry, projection::EntryMessages<'_>),
    ) {
        self.projection_builds.fetch_add(1, Ordering::Relaxed);
        projection::for_each_projection_entry(
            &self.file_entries,
            self.leaf_id.as_deref(),
            !self.is_paged(),
            Some(&self.entry_positions),
            visit,
        );
    }

    /// The per-entry serialized-message FRAGMENTS of this session's current
    /// projection (PIR-SDK-027 round 2): index-aligned with
    /// [`Self::build_session_projection`]'s `entries`, so the snapshot push
    /// can extend a cached fragment vec by the appended entries instead of
    /// re-serializing every retained message on each push. Same paged-contract
    /// as [`Self::build_session_projection`].
    pub fn build_projection_entry_fragments(
        &self,
    ) -> crate::Result<projection::ProjectionEntryFragments> {
        self.projection_builds.fetch_add(1, Ordering::Relaxed);
        // Callers of this seam are JS-facing (the full `{entries, messages}`
        // text contract); the prompt snapshot picks `js_face` per host instead.
        Ok(projection::build_projection_entry_fragments(
            &projection::build_session_projection_indexed(
                &self.file_entries,
                self.leaf_id.as_deref(),
                !self.is_paged(),
                Some(&self.entry_positions),
            ),
            true,
        ))
    }

    /// How many full projections this manager has built (test/profiling
    /// probe). A prompt that runs without compaction builds exactly one:
    /// the pre-compaction projection is reused as the run context instead of
    /// being built a second time.
    #[doc(hidden)]
    pub fn projection_build_count(&self) -> u64 {
        self.projection_builds.load(Ordering::Relaxed)
    }

    // ------------------------------------------------------------------
    // Tree
    // ------------------------------------------------------------------

    /// Build the session entry forest (upstream `getTree`): each node carries
    /// its own entry (a defensive copy — the same JSON shape `getEntries`
    /// serializes), the recursively nested child nodes, and the resolved
    /// label plus label-change timestamp. Orphaned entries are returned as
    /// roots; children are ordered oldest-first by entry timestamp.
    ///
    /// PAGED managers ([`Self::open_paged`]): the forest is built from
    /// [`Self::entries`], i.e. the RESIDENT TAIL WINDOW only — a node whose
    /// parent lies in the skipped prefix becomes a ROOT here, because parent
    /// resolution cannot see the prefix. Whole-session tree consumers must
    /// [`Self::widen_to_full`] first, or use [`Self::for_each_tree_row`],
    /// which streams the prefix into rows without widening. The extension
    /// `ctx.sessionManager` snapshot (`agent_session/session_ctx.rs`) and the
    /// SDK session snapshot (`agent_session/ext_session_ops.rs`, used by
    /// `agent_session/session_store.rs`) build their forest here, so on a
    /// paged manager they carry the window.
    ///
    /// DEEP SESSIONS: a linear session's forest is a chain nested one node per
    /// entry, so the RECURSIVE operations over it (`serde_json::to_value` /
    /// `to_vec` of the forest, `serde_json::Value` equality, and the plain
    /// container drop glue) grow with the session length — a ~1400-entry
    /// session overran a 2 MiB thread stack. The forest itself is built
    /// iteratively, its teardown is iterative ([`TreeChildren`]), and every
    /// in-tree consumer serializes through [`TreeNode::to_value_iterative`] /
    /// [`TreeNode::forest_to_json_iterative`]; a consumer that only needs the
    /// entries should prefer [`Self::for_each_tree_row`], which never builds
    /// the nested chain at all.
    pub fn tree(&self) -> Vec<TreeNode> {
        // Build straight off the live shared list: the old shape first called
        // `entries()` (one deep clone of every entry) and then cloned each
        // entry AGAIN into its `TreeNode`, so one `/tree` paid two full
        // transcript copies. A node must own its entry, so exactly one deep
        // clone per node remains (the `Arc` clone that could avoid it would
        // change the public `TreeNode` shape).
        let mut nodes: BTreeMap<String, TreeNode> = BTreeMap::new();
        let mut file_order: Vec<String> = Vec::with_capacity(self.file_entries.len());
        for entry in self.file_entries.iter().filter(|entry| !entry.is_header()) {
            let id = entry.entry_id().to_owned();
            nodes.insert(
                id.clone(),
                TreeNode {
                    id: id.clone(),
                    entry: entry.as_ref().clone(),
                    label: self.labels_by_id.get(entry.entry_id()).cloned(),
                    label_timestamp: self.label_timestamps_by_id.get(entry.entry_id()).cloned(),
                    children: TreeChildren::default(),
                },
            );
            file_order.push(id);
        }
        // Parent resolution (upstream): `parentId === null` or
        // `parentId === id` is a root; a parent that is not a known entry
        // (orphan) is also a root.
        let mut parent_of: BTreeMap<String, Option<String>> = BTreeMap::new();
        let mut children_of: BTreeMap<String, Vec<String>> = BTreeMap::new();
        for entry in self.file_entries.iter().filter(|entry| !entry.is_header()) {
            let id = entry.entry_id().to_owned();
            let parent = entry
                .parent_id()
                .map(str::to_owned)
                .filter(|parent| *parent != id && nodes.contains_key(parent));
            if let Some(parent) = &parent {
                children_of
                    .entry(parent.clone())
                    .or_default()
                    .push(id.clone());
            }
            parent_of.insert(id, parent);
        }
        // Depth per node via a BFS from the roots. Parent cycles (unreachable
        // from any root) keep no depth and are dropped below, exactly like
        // the previous root-collection behavior.
        let mut depth: BTreeMap<String, usize> = BTreeMap::new();
        let mut frontier: Vec<String> = Vec::new();
        for id in &file_order {
            if parent_of[id.as_str()].is_none() {
                frontier.push(id.clone());
            }
        }
        let mut level = 0_usize;
        while !frontier.is_empty() {
            let mut next: Vec<String> = Vec::new();
            for id in &frontier {
                depth.insert(id.clone(), level);
                if let Some(children) = children_of.get(id) {
                    next.extend(children.iter().cloned());
                }
            }
            frontier = next;
            level += 1;
        }
        let timestamp_of = |id: &str| -> u64 {
            self.by_id
                .get(id)
                .map(|entry| ms_from_iso(entry.timestamp()).unwrap_or(0))
                .unwrap_or(0)
        };
        // Deepest-first extraction builds the nesting iteratively (no
        // recursion; upstream's stack-based sort exists for the same reason):
        // when a node is extracted, every descendant has already pushed
        // itself into it, so its child list is complete and can be ordered
        // (oldest first, newest at bottom — a stable sort keeps file order
        // for equal timestamps).
        let mut ids: Vec<String> = file_order;
        ids.sort_by_key(|id| usize::MAX - depth.get(id).copied().unwrap_or(0));
        let mut roots: Vec<TreeNode> = Vec::new();
        for id in ids {
            let Some(mut node) = nodes.remove(&id) else {
                continue;
            };
            node.children.sort_by_key(|child| timestamp_of(&child.id));
            match parent_of.get(&id).and_then(|parent| parent.clone()) {
                Some(parent) => {
                    // The parent is still in the map for every reachable node
                    // (its depth is smaller, so it extracts later); an already
                    // extracted parent means a cycle no root can reach — the
                    // node is dropped with it.
                    if let Some(parent_node) = nodes.get_mut(&parent) {
                        parent_node.children.push(node);
                    }
                }
                None => roots.push(node),
            }
        }
        roots
    }

    /// Visit every entry of the session tree in the DFS pre-order
    /// [`Self::tree`] nests it, WITHOUT building the nested forest and WITHOUT
    /// materializing a paged session's skipped prefix.
    ///
    /// COMPLETENESS (the contract): the scan covers the WHOLE session for both
    /// managers, so a caller can never mistake a paged window for the tree.
    ///
    /// - A non-paged manager ([`Self::open`]) walks its entries.
    /// - A PAGED manager ([`Self::open_paged`]) holds only its tail window in
    ///   `file_entries`, so the scan first STREAMS the skipped prefix from
    ///   disk one entry at a time ([`Self::for_each_prefix_entry`]) and keeps
    ///   only row metadata per entry — id and its parent occurrence, timestamp,
    ///   kind, display text, tool name, and the label changes in file order. No
    ///   transcript entry is retained, the manager stays paged, and the same
    ///   DFS then runs over prefix plus resident window. The rows and the
    ///   [`TreeScanStats`] are therefore identical to the same session opened
    ///   fully, while [`Self::entries`] / [`Self::resident_entries`] keep
    ///   holding the window: [`TreeScanStats::entries`] counts the streamed
    ///   prefix too, so `stats.entries > self.entries().len()` whenever the
    ///   skipped prefix holds any non-header entry — the counter showing the
    ///   prefix was streamed, not materialized.
    ///
    /// Rows come out exactly as an iterative DFS over `tree()` would visit its
    /// nodes: roots in file order, and each node's children ordered
    /// oldest-first by entry timestamp (stable — equal timestamps keep file
    /// order). `parent_id` is the RESOLVED parent (`None` for a root: no
    /// parent, a self-parent, or a parent id that names no entry), matching
    /// `tree()`; entries unreachable from any root (a parent cycle) are never
    /// visited, again like `tree()`. An id that occurs more than once (invalid
    /// data) is visited once, and its row facts come from the LAST occurrence,
    /// like `by_id` / `tree()`.
    ///
    /// This is the deep-session-safe read face: it holds no node chain and
    /// recurses nowhere, so a 100 MB session's tree can be listed without the
    /// per-entry nesting `tree()` materializes. Callers that need the nested
    /// wire shape use [`TreeNode::to_value_iterative`] /
    /// [`TreeNode::forest_to_json_iterative`] instead.
    pub fn for_each_tree_row<F>(&self, mut visit: F) -> crate::Result<TreeScanStats>
    where
        F: FnMut(&TreeRowMeta),
    {
        if self.paged.is_some() {
            return self.for_each_tree_row_paged(&mut visit);
        }
        let occurrences: Vec<(&str, Option<&str>)> = self
            .file_entries
            .iter()
            .filter(|entry| !entry.is_header())
            .map(|entry| (entry.entry_id(), entry.parent_id()))
            .collect();
        let stats = walk_tree_rows(
            &occurrences,
            |id| {
                self.by_id
                    .get(id)
                    .map(|entry| ms_from_iso(entry.timestamp()).unwrap_or(0))
                    .unwrap_or(0)
            },
            |id| {
                self.by_id.get(id).map(|entry| TreeRowFacts {
                    timestamp_ms: ms_from_iso(entry.timestamp()).unwrap_or(0),
                    label: self.labels_by_id.get(id).cloned(),
                    label_timestamp: self.label_timestamps_by_id.get(id).cloned(),
                    kind_hint: tree_row_kind(entry),
                    preview: tree_row_preview(entry),
                    tool_name: tree_row_tool_name(entry),
                })
            },
            &mut visit,
        );
        Ok(stats)
    }

    /// [`Self::for_each_tree_row`] over a PAGED manager (see that method's docs
    /// for the completeness contract and [`TreeScanStats::entries`] for the
    /// counter proving the prefix was streamed): collect row metadata from the
    /// skipped prefix and the resident window in FILE order, then run the
    /// shared DFS — the same walk a non-paged manager runs, over the whole
    /// entry set.
    fn for_each_tree_row_paged<F>(&self, visit: &mut F) -> crate::Result<TreeScanStats>
    where
        F: FnMut(&TreeRowMeta),
    {
        let mut occurrences: Vec<(String, Option<String>)> = Vec::new();
        // Row facts of the LAST occurrence per id win, exactly like `by_id`
        // (and `tree()`'s id-keyed node map).
        let mut facts: HashMap<String, TreeRowFacts> = HashMap::new();
        // Latest label change per target, applied in FILE order exactly like
        // `build_index` (an empty label clears).
        let mut labels: HashMap<String, (String, String)> = HashMap::new();
        {
            let mut collect = |entry: &FileEntry| {
                if entry.is_header() {
                    return;
                }
                if let FileEntry::Label(label) = entry {
                    let target = label.target_id.clone();
                    match label.label.as_deref().filter(|text| !text.is_empty()) {
                        Some(text) => {
                            labels.insert(target, (text.to_owned(), label.timestamp.clone()));
                        }
                        None => {
                            labels.remove(&target);
                        }
                    }
                }
                let id = entry.entry_id().to_owned();
                facts.insert(
                    id.clone(),
                    TreeRowFacts {
                        timestamp_ms: ms_from_iso(entry.timestamp()).unwrap_or(0),
                        // Labels are resolved below, once the whole scan's
                        // label changes are known.
                        label: None,
                        label_timestamp: None,
                        kind_hint: tree_row_kind(entry),
                        preview: tree_row_preview(entry),
                        tool_name: tree_row_tool_name(entry),
                    },
                );
                occurrences.push((id, entry.parent_id().map(str::to_owned)));
            };
            self.for_each_prefix_entry(|entry| collect(&entry))?;
            for entry in &self.file_entries {
                collect(entry.as_ref());
            }
        }
        for (id, row_facts) in facts.iter_mut() {
            if let Some((text, timestamp)) = labels.get(id) {
                row_facts.label = Some(text.clone());
                row_facts.label_timestamp = Some(timestamp.clone());
            }
        }
        Ok(walk_tree_rows(
            &occurrences,
            |id| facts.get(id).map_or(0, |facts| facts.timestamp_ms),
            |id| facts.get(id).cloned(),
            visit,
        ))
    }
}

/// Per-process rewrite sequence, so two rewrites of the same session path
/// never share a temp file (see [`unique_rewrite_path`]).
static REWRITE_SEQUENCE: AtomicU64 = AtomicU64::new(0);

/// A same-directory, process-unique temp path for one atomic rewrite. The
/// session path plus pid and a process-local counter keeps concurrent
/// rewriters from interleaving their temp contents; the rename stays atomic
/// because the temp lives on the same volume.
fn unique_rewrite_path(path: &Path) -> PathBuf {
    let sequence = REWRITE_SEQUENCE.fetch_add(1, Ordering::Relaxed);
    let mut tmp_name = path.as_os_str().to_os_string();
    tmp_name.push(format!(".tmp.{}.{sequence}", std::process::id()));
    PathBuf::from(tmp_name)
}

/// The temp-file sequence the next rewrite will draw (test probe: a test can
/// place a leftover temp on an upcoming name and pin that the rewrite SKIPS it
/// instead of truncating it).
#[doc(hidden)]
pub fn next_rewrite_temp_sequence() -> u64 {
    REWRITE_SEQUENCE.load(Ordering::Relaxed)
}

/// Temp-file names to try before giving up on a rewrite.
///
/// The name is already unique per process, so a collision means a LEFTOVER
/// temp from a crashed (or still-running) writer that happened to use the same
/// pid (a recycled pid), or the previous pid holder crashed leaving debris.
/// A small bound is enough: every retry takes a fresh process-global sequence
/// number, so the names stay unique.
const REWRITE_TEMP_ATTEMPTS: usize = 8;

/// Create this rewrite's temp file EXCLUSIVELY (`create_new`) next to
/// `session_path`, walking to the next unique name while an existing temp
/// blocks it.
///
/// `create_new` is the invariant, not a detail: truncating an existing temp
/// would erase bytes another writer is still filling, and their contents would
/// then be published as one mixed transcript. A blocked name is therefore
/// skipped, never reused; a rewrite that cannot find a free name fails and
/// leaves the live session file intact. Returns the opened file and the name
/// it was created under (the caller renames exactly that name).
///
/// On Windows a temp another process holds open without delete sharing fails
/// with a sharing violation (raw error 32) rather than `AlreadyExists`, so
/// that is treated as "name taken" too; a genuinely unwritable directory
/// surfaces the same error after the attempts are spent.
fn create_new_rewrite_temp(session_path: &Path) -> std::io::Result<(std::fs::File, PathBuf)> {
    let mut last_error = None;
    for _ in 0..REWRITE_TEMP_ATTEMPTS {
        let candidate = unique_rewrite_path(session_path);
        match std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&candidate)
        {
            Ok(file) => return Ok((file, candidate)),
            Err(error) if is_taken_rewrite_temp(&error) => last_error = Some(error),
            Err(error) => return Err(error),
        }
    }
    Err(last_error.unwrap_or_else(|| {
        std::io::Error::new(
            std::io::ErrorKind::AlreadyExists,
            format!(
                "no free rewrite temp name next to {} after {REWRITE_TEMP_ATTEMPTS} attempts",
                session_path.display()
            ),
        )
    }))
}

/// Whether a `create_new` failure means the temp NAME is taken (retry with the
/// next one) rather than the directory being unwritable.
fn is_taken_rewrite_temp(error: &std::io::Error) -> bool {
    if error.kind() == std::io::ErrorKind::AlreadyExists {
        return true;
    }
    // ERROR_SHARING_VIOLATION: the name exists and its owner holds it open.
    cfg!(windows) && error.raw_os_error() == Some(32)
}

/// Make a completed rename durable by syncing the containing directory.
///
/// On Unix the file's own `sync_all` names only its inode; the rename is
/// durable once the DIRECTORY entry is synced. Windows has no directory
/// handle to sync through `std::fs` and `MoveFileExW` is already durable in
/// the metadata journal, so this is a no-op there. Best-effort: the rename
/// already published a complete file, and a failure here only costs
/// crash durability, which no caller can repair.
fn sync_parent_dir(path: &Path) {
    #[cfg(unix)]
    {
        if let Some(dir) = path
            .parent()
            .and_then(|parent| std::fs::File::open(parent).ok())
        {
            let _ = dir.sync_all();
        }
    }
    #[cfg(not(unix))]
    let _ = path;
}

impl Drop for SessionManager {
    fn drop(&mut self) {
        // Session close is the deferred durability boundary: appends were
        // already written through (a fresh open sees them), so this only
        // makes the tail power-loss durable. Best-effort — Drop has no caller
        // to report to, and the fallback is exactly the pre-deferral state.
        if let Some(file) = &self.append_file {
            let _ = file.sync_all();
        }
    }
}

/// One row's source-independent facts: everything [`TreeRowMeta`] carries
/// except the identity and position fields the DFS fills in. Collected while
/// streaming a paged manager's skipped prefix (metadata only — the entry
/// itself is never retained) or derived from a resident entry on demand.
#[derive(Clone)]
struct TreeRowFacts {
    timestamp_ms: u64,
    label: Option<String>,
    label_timestamp: Option<String>,
    kind_hint: &'static str,
    preview: String,
    tool_name: Option<String>,
}

/// The one DFS behind [`SessionManager::for_each_tree_row`], over `(id, raw
/// parent id)` occurrences in FILE order — the shared walk both managers' scans
/// run, so their rows and stats cannot drift apart.
///
/// Parent resolution, sibling order, the duplicate-id rule and the cycle-
/// skipping visited set mirror [`SessionManager::tree`]; `facts_of` supplies
/// the last occurrence's row facts for an id, `timestamp_of` the sibling sort
/// key.
fn walk_tree_rows<I, FT, FF, FV>(
    occurrences: &[(I, Option<I>)],
    timestamp_of: FT,
    mut facts_of: FF,
    mut visit: FV,
) -> TreeScanStats
where
    I: AsRef<str> + std::ops::Deref<Target = str>,
    FT: Fn(&str) -> u64,
    FF: FnMut(&str) -> Option<TreeRowFacts>,
    FV: FnMut(&TreeRowMeta),
{
    let mut stats = TreeScanStats {
        entries: occurrences.len(),
        ..TreeScanStats::default()
    };
    let mut known: std::collections::BTreeSet<&str> = std::collections::BTreeSet::new();
    for (id, _) in occurrences {
        known.insert(id.as_ref());
    }
    // Parent/children resolution mirrors `tree()`: a parent that is the id
    // itself or names no known entry makes the entry a root. Each occurrence
    // contributes its OWN raw parent, so a duplicate id can hang under two
    // parents (the first visit position wins the row, the last wins the facts).
    let mut children_of: BTreeMap<&str, Vec<&str>> = BTreeMap::new();
    let mut roots: Vec<&str> = Vec::new();
    for (id, parent) in occurrences {
        let id = id.as_ref();
        let parent = parent
            .as_deref()
            .filter(|parent| *parent != id && known.contains(*parent));
        match parent {
            Some(parent) => children_of.entry(parent).or_default().push(id),
            None => roots.push(id),
        }
    }
    // Children oldest-first (a stable sort keeps file order for equal
    // timestamps), the `tree()` ordering.
    for children in children_of.values_mut() {
        children.sort_by_key(|id| timestamp_of(id));
    }
    // DFS pre-order with an explicit worklist; `depth` rides the frame.
    // `known` doubles as the visited set after resolution: a DUPLICATE entry
    // id (invalid data) would otherwise be reported once per entry, while
    // `tree()`'s id-keyed node map visits it once.
    let mut stack: Vec<(&str, usize, Option<&str>)> =
        roots.iter().rev().map(|id| (*id, 0_usize, None)).collect();
    while let Some((id, depth, parent)) = stack.pop() {
        if !known.remove(id) {
            continue;
        }
        let Some(row_facts) = facts_of(id) else {
            continue;
        };
        let row = TreeRowMeta {
            id: id.to_owned(),
            parent_id: parent.map(str::to_owned),
            depth,
            timestamp_ms: row_facts.timestamp_ms,
            label: row_facts.label,
            label_timestamp: row_facts.label_timestamp,
            kind_hint: row_facts.kind_hint,
            preview: row_facts.preview,
            tool_name: row_facts.tool_name,
        };
        visit(&row);
        stats.rows += 1;
        stats.max_depth = stats.max_depth.max(depth);
        if depth == 0 {
            stats.roots += 1;
        }
        if let Some(children) = children_of.get(id) {
            for child in children.iter().rev() {
                stack.push((child, depth + 1, Some(id)));
            }
        }
    }
    stats
}

/// A node in the session entry forest (upstream `SessionTreeNode`,
/// session-manager.ts:199-207): the entry itself, the child nodes, and the
/// resolved label for the entry plus the timestamp of its latest label
/// change. `entry` serializes exactly like one `get_entries` entry (the same
/// `FileEntry` wire shape); `id` and `label` are kept from the previous flat
/// shape for compatibility.
///
/// The DERIVED `Serialize` recurses one level per nested entry (a long linear
/// session is a chain one node per entry), so in-tree callers serialize
/// through [`TreeNode::to_value_iterative`] /
/// [`TreeNode::forest_to_json_iterative`], which emit the identical wire
/// shape without the recursion.
#[derive(Debug, Clone, PartialEq, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct TreeNode {
    /// The entry at this node (its `id` is the node id).
    pub entry: FileEntry,
    /// Child nodes, ordered oldest-first by entry timestamp.
    pub children: TreeChildren,
    /// Resolved label for this entry, if any.
    pub label: Option<String>,
    /// Timestamp of the latest label change for this entry, if any
    /// (`None` is omitted on the wire, upstream `labelTimestamp?: string`).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub label_timestamp: Option<String>,
    /// The entry id (compatibility alias of `entry.id`).
    pub id: String,
}

/// The children of one [`TreeNode`], torn down ITERATIVELY.
///
/// A bare `Vec<TreeNode>` gets the compiler's recursive drop glue: dropping a
/// linear session's forest then walks one stack frame per entry, which
/// overran a 2 MiB thread at ~1400 entries. Dismantling here — every node's
/// children are moved onto an explicit worklist before the node itself is
/// dropped — keeps the teardown at constant stack depth no matter how long
/// the session is.
///
/// It derefs to `Vec<TreeNode>` (and iterates like one), so the tree builders
/// and consumers keep their `Vec` spelling; `#[serde(transparent)]` keeps the
/// `TreeNode` JSON byte-identical to the former `Vec` field.
#[derive(Debug, Clone, Default, PartialEq, serde::Serialize)]
#[serde(transparent)]
pub struct TreeChildren(Vec<TreeNode>);

impl TreeChildren {
    /// The children as a slice.
    pub fn as_slice(&self) -> &[TreeNode] {
        &self.0
    }

    /// Number of children.
    pub fn len(&self) -> usize {
        self.0.len()
    }

    /// Whether this node has no children.
    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }
}

impl From<Vec<TreeNode>> for TreeChildren {
    fn from(children: Vec<TreeNode>) -> Self {
        Self(children)
    }
}

impl std::ops::Deref for TreeChildren {
    type Target = Vec<TreeNode>;

    fn deref(&self) -> &Self::Target {
        &self.0
    }
}

impl std::ops::DerefMut for TreeChildren {
    fn deref_mut(&mut self) -> &mut Self::Target {
        &mut self.0
    }
}

impl IntoIterator for TreeChildren {
    type Item = TreeNode;
    type IntoIter = std::vec::IntoIter<TreeNode>;

    fn into_iter(mut self) -> Self::IntoIter {
        // The inner vector moves out; `self` then drops with an empty list
        // (see the `Drop` impl below for why the teardown is explicit).
        std::mem::take(&mut self.0).into_iter()
    }
}

impl<'a> IntoIterator for &'a TreeChildren {
    type Item = &'a TreeNode;
    type IntoIter = std::slice::Iter<'a, TreeNode>;

    fn into_iter(self) -> Self::IntoIter {
        self.0.iter()
    }
}

impl Drop for TreeChildren {
    fn drop(&mut self) {
        // See the type docs: an explicit worklist replaces the recursive drop
        // glue. Each `node` is dropped with EMPTY children, so the drop that
        // follows never descends another level.
        let mut pending: Vec<TreeNode> = std::mem::take(&mut self.0);
        while let Some(mut node) = pending.pop() {
            pending.extend(std::mem::take(&mut node.children.0));
        }
    }
}

impl TreeNode {
    /// Serialize a whole forest to a [`serde_json::Value`], iteratively.
    ///
    /// The result is exactly `serde_json::to_value(forest)`: same keys, same
    /// insertion order (`entry`, `children`, `label` — always present, `null`
    /// when unset — `labelTimestamp` only when set, then `id`), same child
    /// order. The forest is dismantled as it converts, so neither the
    /// conversion nor the teardown of the consumed forest recurses over the
    /// nesting.
    ///
    /// TEARDOWN CONTRACT: the returned value is a chain nested one level per
    /// entry, and `serde_json::Value` has no iterative drop. Whoever ends up
    /// owning it must move it (never `clone()` / `==` / `to_value` /
    /// `to_string` it, all of which recurse per level) and tear it down with
    /// [`crate::session_manager::json_depth::drop_value_iteratively`] rather
    /// than letting the drop glue walk the chain. Callers that only need the
    /// JSON text should use [`Self::forest_to_json_iterative`] and never build
    /// the nested value at all.
    pub fn to_value_iterative(forest: Vec<TreeNode>) -> JsonValue {
        // `Finish` carries the node's own value with its `children` key still
        // holding the empty placeholder; it is replaced in place (retaining
        // its position) once the children are collected.
        enum Work {
            Node(Box<TreeNode>),
            Finish { node: JsonValue, children: usize },
        }
        let mut work: Vec<Work> = forest
            .into_iter()
            .rev()
            .map(|node| Work::Node(Box::new(node)))
            .collect();
        let mut done: Vec<JsonValue> = Vec::new();
        while let Some(item) = work.pop() {
            match item {
                Work::Node(node) => {
                    let mut node = *node;
                    let children = std::mem::take(&mut node.children);
                    let value = node_value_without_children(&node);
                    if children.is_empty() {
                        done.push(value);
                    } else {
                        work.push(Work::Finish {
                            node: value,
                            children: children.len(),
                        });
                        // Reversed so the first child is finished first.
                        for child in children.into_iter().rev() {
                            work.push(Work::Node(Box::new(child)));
                        }
                    }
                }
                Work::Finish { mut node, children } => {
                    let split = done.len().saturating_sub(children);
                    let kids = done.split_off(split);
                    if let Some(object) = node.as_object_mut() {
                        object.insert(String::from("children"), JsonValue::Array(kids));
                    }
                    done.push(node);
                }
            }
        }
        JsonValue::Array(done)
    }

    /// The JSON TEXT of a whole forest, produced iteratively.
    ///
    /// Exactly the bytes `serde_json::to_string(&serde_json::to_value(forest))`
    /// produces (compact form, the same key order). Used by hosts that must
    /// return the tree inside a JSON string (the SDK session bridge): the
    /// `Value` route recurses one serializer frame per nesting level, so a
    /// long linear session overruns the calling thread's stack.
    pub fn forest_to_json_iterative(forest: Vec<TreeNode>) -> String {
        enum Item {
            Node(TreeNode),
            /// The node's `entry` and opening of `children` are written; close
            /// the array, write the remaining fields, close the object.
            Tail(TreeNode),
        }
        // One "have we written a value into this array yet" flag per OPEN
        // array, so commas never need lookahead.
        let mut open_arrays: Vec<bool> = vec![true];
        let mut stack: Vec<Item> = forest.into_iter().rev().map(Item::Node).collect();
        let mut out = String::new();
        out.push('[');
        while let Some(item) = stack.pop() {
            match item {
                Item::Node(mut node) => {
                    if let Some(first) = open_arrays.last_mut() {
                        if *first {
                            *first = false;
                        } else {
                            out.push(',');
                        }
                    }
                    out.push_str("{\"entry\":");
                    out.push_str(&json_text_of(&node.entry));
                    out.push_str(",\"children\":[");
                    open_arrays.push(true);
                    let children = std::mem::take(&mut node.children);
                    stack.push(Item::Tail(node));
                    for child in children.into_iter().rev() {
                        stack.push(Item::Node(child));
                    }
                }
                Item::Tail(node) => {
                    open_arrays.pop();
                    out.push(']');
                    out.push_str(",\"label\":");
                    out.push_str(&json_text_of(&node.label));
                    if let Some(timestamp) = &node.label_timestamp {
                        out.push_str(",\"labelTimestamp\":");
                        out.push_str(&json_text_of(timestamp));
                    }
                    out.push_str(",\"id\":");
                    out.push_str(&json_text_of(&node.id));
                    out.push('}');
                }
            }
        }
        out.push(']');
        out
    }
}

/// One node's value WITHOUT its children: the keys are inserted in the
/// derived serialization order (`entry`, `children` placeholder, `label`,
/// optional `labelTimestamp`, `id`) so replacing the placeholder keeps the
/// insertion order — and therefore the bytes — of `serde_json::to_value`.
fn node_value_without_children(node: &TreeNode) -> JsonValue {
    let mut object = serde_json::Map::new();
    object.insert(String::from("entry"), json_value_of(&node.entry));
    object.insert(String::from("children"), JsonValue::Array(Vec::new()));
    object.insert(String::from("label"), json_value_of(&node.label));
    if let Some(timestamp) = &node.label_timestamp {
        object.insert(String::from("labelTimestamp"), json_value_of(timestamp));
    }
    object.insert(String::from("id"), json_value_of(&node.id));
    JsonValue::Object(object)
}

/// `serde_json` value of one leaf, `null` when it cannot be encoded (the same
/// fallback the tree call sites apply to a failed `to_value`).
fn json_value_of<T: serde::Serialize + ?Sized>(value: &T) -> JsonValue {
    match serde_json::to_value(value) {
        Ok(value) => value,
        Err(_) => JsonValue::Null,
    }
}

/// `serde_json` text of one leaf, `null` when it cannot be encoded (the same
/// fallback [`json_value_of`] applies).
fn json_text_of<T: serde::Serialize + ?Sized>(value: &T) -> String {
    match serde_json::to_string(value) {
        Ok(text) => text,
        Err(_) => String::from("null"),
    }
}

/// One flat row of [`SessionManager::for_each_tree_row`]: the entry identity
/// and the two facts a listing needs (where it sits, how deep), plus the
/// resolved label and the display facts (a bounded text preview, and the tool
/// name of a result).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TreeRowMeta {
    /// The entry id.
    pub id: String,
    /// The RESOLVED parent (`None` for a root: no parent, a self-parent, or a
    /// parent id that names no entry) — the same resolution `tree()` nests.
    pub parent_id: Option<String>,
    /// Depth from the root (0 for a root).
    pub depth: usize,
    /// Entry timestamp in epoch milliseconds (`0` when unparsable).
    pub timestamp_ms: u64,
    /// Resolved label for this entry, if any.
    pub label: Option<String>,
    /// Timestamp of the latest label change for this entry, if any.
    pub label_timestamp: Option<String>,
    /// The entry kind, refined for messages by their role: `user_message`,
    /// `assistant_message`, `tool_result`, `system_message`,
    /// `developer_message`, `custom`, `custom_message`, `compaction`,
    /// `branch_summary`, `usage`, `label`, `thinking_level_change`,
    /// `model_change`, `session_info`, or `context_edit`.
    pub kind_hint: &'static str,
    /// Flattened text preview: the entry's text blocks CONCATENATED in order
    /// (the flattening the `/tree` picker shows for a message row),
    /// whitespace-normalized and capped at [`TREE_ROW_PREVIEW_CHARS`]
    /// characters; empty when the entry carries no previewable text.
    ///
    /// This is the display text for the text kinds; a `tool_result` row
    /// displays as `[tool_name]` and a compaction/custom row has no text of
    /// its own (the picker falls back to a short id label).
    pub preview: String,
    /// The tool a `tool_result` entry records (`Some("")` for an empty name),
    /// `None` for every other kind — the fact behind the picker's
    /// `[tool_name]` row, which `preview` (the result's text) cannot express.
    pub tool_name: Option<String>,
}

/// The entry set of a [`SessionManager::for_each_tree_row`] scan.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct TreeScanStats {
    /// Non-header entries in the SCANNED SET: the manager's own entries for a
    /// non-paged session, and for a PAGED one the resident window PLUS the
    /// skipped prefix's non-header entries streamed from disk — i.e. the same
    /// count a full open reports, never a silently resident-only count. On a
    /// paged manager `resident_entries()` is `[prepended header] + window`, so
    /// the comparison uses the resident NON-HEADER count:
    /// `entries > resident_entries().len() - 1` whenever the skipped prefix
    /// holds any non-header entry (the header is not counted here), so the
    /// counter shows the prefix was streamed rather than materialized.
    pub entries: usize,
    /// Rows the DFS visited (entries reachable from a root).
    pub rows: usize,
    /// Roots the DFS started from.
    pub roots: usize,
    /// Deepest visited depth (0 for a flat forest; also 0 when nothing was
    /// visited).
    pub max_depth: usize,
}

/// Preview cap for [`TreeRowMeta::preview`] (the `/tree` row convention).
pub const TREE_ROW_PREVIEW_CHARS: usize = 120;

/// [`TreeRowMeta::kind_hint`] for one entry.
fn tree_row_kind(entry: &FileEntry) -> &'static str {
    match entry {
        FileEntry::Session(_) => "session",
        FileEntry::Message(message) => match &message.message {
            StoredMessage::User(user) => match user.role {
                pir_ai_types::UserRole::User => "user_message",
                pir_ai_types::UserRole::System => "system_message",
                pir_ai_types::UserRole::Developer => "developer_message",
            },
            StoredMessage::Assistant(_) => "assistant_message",
            StoredMessage::ToolResult(_) => "tool_result",
            StoredMessage::System(_) => "system_message",
            StoredMessage::BashExecution(_) => "bash_execution",
            StoredMessage::Custom(_) => "custom",
        },
        FileEntry::ThinkingLevelChange(_) => "thinking_level_change",
        FileEntry::ModelChange(_) => "model_change",
        FileEntry::Usage(_) => "usage",
        FileEntry::Compaction(_) => "compaction",
        FileEntry::BranchSummary(_) => "branch_summary",
        FileEntry::Custom(_) => "custom",
        FileEntry::CustomMessage(_) => "custom_message",
        FileEntry::ContextEdit(_) => "context_edit",
        FileEntry::Label(_) => "label",
        FileEntry::SessionInfo(_) => "session_info",
    }
}

/// [`TreeRowMeta::preview`] for one entry (bounded, allocation-light). Text
/// blocks are CONCATENATED (no separator), the flattening the `/tree` picker
/// has always applied to a message row, so a row's `preview` reproduces that
/// display byte for byte.
fn tree_row_preview(entry: &FileEntry) -> String {
    use pir_ai_types::ContentBlock;
    let text_of = |content: &[ContentBlock]| -> String {
        content
            .iter()
            .filter_map(|block| match block {
                ContentBlock::Text(text) => Some(text.text.as_str()),
                _ => None,
            })
            .collect::<String>()
    };
    // Content-block arrays of custom messages/custom entries carry the text
    // under a `text` key (the same reduction the context conversion uses).
    let text_of_value = |content: &JsonValue| -> String {
        match content {
            JsonValue::String(text) => text.clone(),
            JsonValue::Array(blocks) => blocks
                .iter()
                .filter_map(|block| block.get("text").and_then(JsonValue::as_str))
                .collect::<Vec<_>>()
                .join(" "),
            _ => String::new(),
        }
    };
    let raw = match entry {
        FileEntry::Message(message) => match &message.message {
            StoredMessage::User(user) => text_of(&user.content),
            StoredMessage::Assistant(assistant) => text_of(&assistant.content),
            StoredMessage::ToolResult(result) => text_of(&result.content),
            StoredMessage::System(system) => system.content.clone(),
            StoredMessage::BashExecution(bash) => bash.output.clone(),
            StoredMessage::Custom(custom) => text_of_value(&custom.content),
        },
        FileEntry::Compaction(compaction) => compaction.summary.clone(),
        FileEntry::BranchSummary(summary) => summary.summary.clone(),
        FileEntry::CustomMessage(custom) => text_of_value(&custom.content),
        _ => String::new(),
    };
    let normalized: String = raw
        .chars()
        .map(|character| match character {
            '\n' | '\t' => ' ',
            other => other,
        })
        .collect();
    normalized
        .trim()
        .chars()
        .take(TREE_ROW_PREVIEW_CHARS)
        .collect()
}

/// [`TreeRowMeta::tool_name`] for one entry: the tool a result came from
/// (`None` for every non-result entry).
fn tree_row_tool_name(entry: &FileEntry) -> Option<String> {
    match entry {
        FileEntry::Message(message) => match &message.message {
            StoredMessage::ToolResult(result) => Some(result.tool_name.clone()),
            _ => None,
        },
        _ => None,
    }
}

fn set_parent_id(entry: &mut FileEntry, parent_id: Option<String>) {
    match entry {
        FileEntry::Message(inner) => inner.parent_id = parent_id,
        FileEntry::ThinkingLevelChange(inner) => inner.parent_id = parent_id,
        FileEntry::ModelChange(inner) => inner.parent_id = parent_id,
        FileEntry::Usage(inner) => inner.parent_id = parent_id,
        FileEntry::BranchSummary(inner) => inner.parent_id = parent_id,
        FileEntry::Custom(inner) => inner.parent_id = parent_id,
        FileEntry::CustomMessage(inner) => inner.parent_id = parent_id,
        FileEntry::ContextEdit(inner) => inner.parent_id = parent_id,
        FileEntry::Label(inner) => inner.parent_id = parent_id,
        FileEntry::SessionInfo(inner) => inner.parent_id = parent_id,
        FileEntry::Session(_) | FileEntry::Compaction(_) => {}
    }
}
