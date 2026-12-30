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
use std::cell::Cell;
use std::collections::{BTreeMap, HashMap};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::SystemTime;
pub use types::{
    assert_valid_session_id, iso_from_ms, ms_from_iso, new_entry_id, new_session_id,
    BranchSummaryEntry, CompactionEntry, ContextEditEntry, ContextEditReplacement, CustomEntry,
    CustomMessageEntry, FileEntry, LabelEntry, MessageEntry, ModelChangeEntry, SessionHeader,
    SessionInfoEntry, StoredBashExecutionMessage, StoredMessage, StoredSystemMessage,
    ThinkingLevelChangeEntry, UsageEntry, CURRENT_SESSION_VERSION,
};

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
#[cfg_attr(not(feature = "session"), allow(dead_code))]
mod metrics;
#[allow(unused_imports)] // glob re-export keeps each item's own visibility
pub use metrics::*;
#[cfg_attr(not(feature = "session"), allow(dead_code))]
mod paths;
#[allow(unused_imports)] // glob re-export keeps each item's own visibility
pub use paths::*;
#[cfg_attr(not(feature = "session"), allow(dead_code))]
mod listing_types;
#[allow(unused_imports)] // glob re-export keeps each item's own visibility
pub use listing_types::*;
#[cfg_attr(not(feature = "session"), allow(dead_code))]
mod loader;
#[allow(unused_imports)] // glob re-export keeps each item's own visibility
pub use loader::*;
#[cfg_attr(not(feature = "session"), allow(dead_code))]
mod load_retry;
#[allow(unused_imports)] // glob re-export keeps each item's own visibility
pub use load_retry::*;
#[cfg_attr(not(feature = "session"), allow(dead_code))]
mod peek;
#[allow(unused_imports)] // glob re-export keeps each item's own visibility
pub use peek::*;
#[cfg_attr(not(feature = "session"), allow(dead_code))]
mod jsonl_io;
#[allow(unused_imports)] // glob re-export keeps each item's own visibility
pub use jsonl_io::*;
#[cfg_attr(not(feature = "session"), allow(dead_code))]
mod api_types;
#[allow(unused_imports)] // glob re-export keeps each item's own visibility
pub use api_types::*;
#[cfg_attr(not(feature = "session"), allow(dead_code))]
mod rewrite;
#[allow(unused_imports)] // glob re-export keeps each item's own visibility
pub use rewrite::*;
#[cfg_attr(not(feature = "session"), allow(dead_code))]
mod tree_rows;
#[allow(unused_imports)] // glob re-export keeps each item's own visibility
pub use tree_rows::*;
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
/// while removing an open+read+`set_times` from every append. The cadence is
/// kept on an in-memory monotonic clock ([`SessionWriterLock::heartbeat_ticks`])
/// rather than by stat-ing the lock file's mtime, which cost a
/// `symlink_metadata` (22 us p50) on EVERY appended row. Nobody but this owner
/// ever changes its lock's mtime — a live lock is never reclaimed and a dead
/// one is removed, not touched — so the two clocks measure the same interval,
/// and the in-memory one is also immune to wall-clock jumps. This clock
/// throttles the HEARTBEAT WRITE only; it never delays a check of the
/// transcript under the append handle.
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
    /// Monotonic time base for [`Self::heartbeat_ticks`]; set at acquisition.
    started: std::time::Instant,
    /// `started.elapsed()` — in nanoseconds — at the last refresh of the lock
    /// file's mtime ([`Self::touch`]). `0` means "acquired just now": the
    /// acquisition itself wrote the file, so its mtime is maximally young and
    /// the first heartbeat is due exactly one cadence later. Atomic so
    /// `touch(&self)` (reached from `SessionManager::sync_now(&self)`) needs
    /// no `&mut`; a relaxed load/store is enough because only the owning
    /// manager ever writes it and a stale read only re-runs the refresh.
    heartbeat_ticks: std::sync::atomic::AtomicU64,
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
    unparsed_raw_lines: Vec<Arc<str>>,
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
    /// Number of entries this manager has STREAMED out of a paged session's
    /// skipped prefix (every `for_each_prefix_entry` / `find_prefix_entry`
    /// call). Test/profiling probe: the tab title's first-user read must stop
    /// at the first user entry instead of parsing the whole prefix, and a
    /// named session must not scan it at all.
    prefix_entries_visited: AtomicU64,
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
// `#[doc(hidden)]` profiling probes for the append handle and the header-only
// listing (both counted PER FILE, so the tests can pin "no reopen on the happy
// path" and "one open per listed session").
#[doc(hidden)]
pub use impl_1::{reset_session_append_reopens, session_append_reopens};
#[doc(hidden)]
pub use impl_3::{reset_session_header_list_opens, session_header_list_opens};
mod tree;
mod writer_lock;
#[allow(unused_imports)] // the row-facts struct feeds `walk_tree_rows`
pub(crate) use tree::*;
