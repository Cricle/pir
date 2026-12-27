use super::*;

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
pub(crate) const MAX_CONCURRENT_SESSION_INFO_LOADS: usize = 10;

/// Candidate count at which [`SessionManager::list_sessions_cancellable`]
/// switches from its sequential loop to the worker pool. Below it the listing
/// keeps the exact pre-existing behavior (one file at a time, one progress
/// call per file in file order, the cancel signal polled before every file)
/// and spawns no thread, so tiny directories are untouched.
#[cfg(feature = "session")]
pub(crate) const CONCURRENT_LISTING_MIN_FILES: usize = 64;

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
