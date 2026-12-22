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

// Sub-module surfaces: the items below the facade keep their historical
// paths through these glob re-exports; siblings reach them via `super::`.

mod parse;
#[allow(unused_imports)] // helpers stay crate-visible through the facade path
pub(crate) use parse::*;
mod listing;
#[allow(unused_imports)] // helpers stay crate-visible through the facade path
pub(crate) use listing::*;
mod write_path;
#[allow(unused_imports)] // helpers stay crate-visible through the facade path
pub(crate) use write_path::*;
mod impl_0;
mod impl_1;
mod impl_2;
mod impl_3;
mod impl_4;
mod impl_5;
mod impl_6;
mod tree;
mod writer_lock;
#[allow(unused_imports)] // the row-facts struct feeds `walk_tree_rows`
pub(crate) use tree::*;
