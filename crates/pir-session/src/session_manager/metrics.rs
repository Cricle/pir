use super::*;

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
pub(crate) static SESSION_LIST_FILE_READS: AtomicU64 = AtomicU64::new(0);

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
pub(crate) static SESSION_LIST_FILE_READS_BY_DIR: std::sync::Mutex<
    std::collections::BTreeMap<PathBuf, u64>,
> = std::sync::Mutex::new(std::collections::BTreeMap::new());

/// Whether anyone armed the per-directory counter. `reset_…_in` sets it and
/// nothing clears it: an unarmed build pays ONE relaxed atomic load per
/// listed file and touches no path or lock, so the production listing path
/// is unchanged (the probe is only ever armed by tests).
pub(crate) static SESSION_LIST_FILE_READS_BY_DIR_ARMED: std::sync::atomic::AtomicBool =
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
pub(crate) fn normalize_session_dir_key(dir: &Path) -> PathBuf {
    std::fs::canonicalize(dir).unwrap_or_else(|_| dir.to_path_buf())
}

/// Bump the per-directory listing counter for `dir` (see
/// [`session_list_file_reads_in`]).
pub(crate) fn record_session_list_file_read_in(dir: &Path) {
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
pub(crate) static SESSION_HEADER_LIST_FILE_READS: AtomicU64 = AtomicU64::new(0);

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
pub(crate) static SESSION_HEADER_LIST_STALL: std::sync::Mutex<
    Option<(PathBuf, std::time::Duration)>,
> = std::sync::Mutex::new(None);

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

pub(crate) fn take_session_header_listing_stall(session_dir: &Path) -> Option<std::time::Duration> {
    let mut slot = SESSION_HEADER_LIST_STALL
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    match slot.as_ref() {
        Some((path, _)) if path == session_dir => slot.take().map(|(_, stall)| stall),
        _ => None,
    }
}
