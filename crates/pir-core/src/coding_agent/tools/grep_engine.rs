//! Shared in-process ripgrep search core: the walk + match loop used by both
//! the `grep` tool and the standalone `pir grep` command (single source of
//! truth, no duplicated search logic).
//!
//! The engine runs ripgrep's own crates (`grep-searcher` / `grep-regex` /
//! `ignore`) in-process instead of spawning an external binary. A walk or
//! per-file read error is skipped while other files remain searchable (rg's
//! best-effort behavior); if nothing could be searched at all, the first
//! error is returned instead of a misleading empty result. Pattern and glob
//! errors are reported to the caller.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::Mutex;

/// One raw match or surrounding context line from the in-process searcher.
pub struct RawMatch {
    pub path: PathBuf,
    pub line_number: u64,
    pub line_text: String,
    /// True for a surrounding context line (upstream rg `context` event).
    pub is_context: bool,
}

/// Run-wide collection state shared by every per-file sink: the match limit
/// and its trailing context span files, and the byte budget is a total, not a
/// per-file allowance (upstream grep.ts:184-230 `matchCount`/`limitHit`/
/// `trailingContextEnd`/`lastFile`).
struct CollectState {
    matches: Vec<RawMatch>,
    match_count: usize,
    /// Set at the last allowed match. The searcher still delivers that
    /// match's trailing context, kept up to `trailing_context_end`, and the
    /// limit notice waits for proof of one more match (#11705).
    limit_hit: bool,
    trailing_context_end: u64,
    last_file: Option<PathBuf>,
    /// Retained match/context text bytes the WHOLE search may keep.
    retained_bytes: usize,
    limit_reached: bool,
    byte_limit_reached: bool,
}

/// One candidate match/context line collected by the parallel walk.
///
/// The walk cannot decide the run-wide selection while it runs: with several
/// walker threads the order matches arrive in is scheduling-dependent, so a
/// streaming cap would keep a different subset on every run (review rv-core-b).
/// The walk therefore keeps only the `bound` SMALLEST keys
/// `(path, line, is_context)` — the set of the K smallest keys is independent
/// of arrival order — and [`select_candidates`] applies the limit, the
/// trailing-context window and the proof-of-one-more rule afterwards, in that
/// deterministic order.
struct Candidate {
    entry: RawMatch,
    bytes: usize,
}

impl Ord for Candidate {
    fn cmp(&self, other: &Self) -> std::cmp::Ordering {
        self.entry
            .path
            .cmp(&other.entry.path)
            .then(self.entry.line_number.cmp(&other.entry.line_number))
            .then(self.entry.is_context.cmp(&other.entry.is_context))
    }
}

impl PartialOrd for Candidate {
    fn partial_cmp(&self, other: &Self) -> Option<std::cmp::Ordering> {
        Some(self.cmp(other))
    }
}

impl PartialEq for Candidate {
    fn eq(&self, other: &Self) -> bool {
        self.cmp(other) == std::cmp::Ordering::Equal
    }
}

impl Eq for Candidate {}

/// The bounded, order-independent candidate set (a max-heap by key): every
/// push keeps at most [`Self::bound`] entries, dropping the largest key, and
/// trims to the retained-text budget by dropping the largest keys first. Both
/// evictions are deterministic, so the surviving set depends only on the
/// files' contents, never on the walk's scheduling.
struct CandidateSet {
    heap: std::collections::BinaryHeap<Candidate>,
    bound: usize,
    max_bytes: Option<usize>,
    bytes: usize,
    byte_limit_reached: bool,
    aborted: bool,
}

impl CandidateSet {
    fn new(bound: usize, max_bytes: Option<usize>) -> Self {
        Self {
            heap: std::collections::BinaryHeap::new(),
            bound,
            max_bytes,
            bytes: 0,
            byte_limit_reached: false,
            aborted: false,
        }
    }

    fn push(&mut self, entry: RawMatch) {
        let bytes = entry.line_text.len();
        self.bytes = self.bytes.saturating_add(bytes);
        self.heap.push(Candidate { entry, bytes });
        if self.heap.len() > self.bound {
            if let Some(dropped) = self.heap.pop() {
                self.bytes = self.bytes.saturating_sub(dropped.bytes);
            }
        }
        if let Some(max_bytes) = self.max_bytes {
            while self.bytes > max_bytes {
                let Some(dropped) = self.heap.pop() else {
                    break;
                };
                self.bytes = self.bytes.saturating_sub(dropped.bytes);
                self.byte_limit_reached = true;
            }
        }
    }
}

/// The candidate bound for one selection: enough entries to reproduce the
/// first `limit` matches AND their surrounding context (each match can carry
/// at most `2 * context` context lines) plus the one-more-match proof and the
/// trailing window. `usize::MAX` (the CLI's "no limit") saturates, i.e. no
/// eviction, like the old unbounded collection.
fn candidate_bound(limit: usize, context: usize) -> usize {
    limit
        .saturating_add(1)
        .saturating_mul(context.saturating_mul(2).saturating_add(1))
        .saturating_add(context.saturating_mul(2))
        .saturating_add(8)
}

/// Collecting sink over one file's matches: records the line as a candidate
/// and stops only on abort. The run-wide limit/byte selection is decided after
/// the walk by [`select_candidates`], never here (see [`Candidate`]).
///
/// The set is shared by every walker thread and locked per MATCH EVENT, never
/// across a file: the searcher's line scanning between matches stays
/// lock-free, which is what makes the parallel walk scale. Locking is
/// uncontended in practice — a match is rare relative to the lines scanned.
struct CollectSink<'a> {
    path: &'a Path,
    abort: &'a AtomicBool,
    state: &'a Mutex<CandidateSet>,
}

impl CollectSink<'_> {
    /// Trim the line terminator at the BYTE level: CR/LF are ASCII (never
    /// part of a multi-byte sequence), so a lone CR inside the line stays
    /// content (upstream `replace(/\r?\n?$/, "")`).
    fn trimmed(raw: &[u8]) -> &[u8] {
        let mut trimmed_len = raw.len();
        while trimmed_len > 0 && matches!(raw[trimmed_len - 1], b'\n' | b'\r') {
            trimmed_len -= 1;
        }
        &raw[..trimmed_len]
    }
}

impl grep_searcher::Sink for CollectSink<'_> {
    type Error = std::io::Error;

    fn matched(
        &mut self,
        _searcher: &grep_searcher::Searcher,
        mat: &grep_searcher::SinkMatch<'_>,
    ) -> Result<bool, Self::Error> {
        let mut state = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if self.abort.load(Ordering::SeqCst) {
            state.aborted = true;
            return Ok(false);
        }
        let line_number = mat.line_number().unwrap_or(0);
        state.push(RawMatch {
            path: self.path.to_path_buf(),
            line_number,
            line_text: String::from_utf8_lossy(Self::trimmed(mat.bytes())).into_owned(),
            is_context: false,
        });
        Ok(true)
    }

    fn context(
        &mut self,
        _searcher: &grep_searcher::Searcher,
        context: &grep_searcher::SinkContext<'_>,
    ) -> Result<bool, Self::Error> {
        let mut state = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if self.abort.load(Ordering::SeqCst) {
            state.aborted = true;
            return Ok(false);
        }
        let line_number = context.line_number().unwrap_or(0);
        state.push(RawMatch {
            path: self.path.to_path_buf(),
            line_number,
            line_text: String::from_utf8_lossy(Self::trimmed(context.bytes())).into_owned(),
            is_context: true,
        });
        Ok(true)
    }
}

/// Apply the run-wide selection to the sorted candidates: exactly the
/// streaming rules the sink used to apply on arrival (the limit, the
/// trailing-context window of the last allowed match, and the one-more-match
/// proof), now over a deterministic `(path, line)`-ordered stream.
fn select_candidates(
    entries: Vec<RawMatch>,
    context: usize,
    limit: usize,
    byte_limit_reached: bool,
) -> CollectState {
    let mut state = CollectState {
        matches: Vec::new(),
        match_count: 0,
        limit_hit: false,
        trailing_context_end: 0,
        last_file: None,
        retained_bytes: 0,
        limit_reached: false,
        byte_limit_reached,
    };
    for entry in entries {
        let line_number = entry.line_number;
        let in_window = state.limit_hit
            && state.last_file.as_deref() == Some(entry.path.as_path())
            && line_number <= state.trailing_context_end;
        if entry.is_context {
            if !state.limit_hit || in_window {
                state.retained_bytes = state.retained_bytes.saturating_add(entry.line_text.len());
                state.matches.push(entry);
            }
            continue;
        }
        if state.limit_hit {
            // A match inside the last allowed match's trailing context is
            // shown as a context line; the match itself proves the limit.
            if in_window {
                let mut entry = entry;
                entry.is_context = true;
                state.retained_bytes = state.retained_bytes.saturating_add(entry.line_text.len());
                state.matches.push(entry);
            }
            state.limit_reached = true;
            continue;
        }
        state.retained_bytes = state.retained_bytes.saturating_add(entry.line_text.len());
        state.last_file = Some(entry.path.clone());
        state.matches.push(entry);
        state.match_count += 1;
        if state.match_count >= limit {
            state.limit_hit = true;
            state.trailing_context_end = line_number.saturating_add(context as u64);
        }
    }
    state
}

/// Search parameters for [`search_sync`] / [`search_matches`].
pub struct SearchRequest<'a> {
    pub root: &'a Path,
    pub is_directory: bool,
    pub pattern: &'a str,
    pub ignore_case: bool,
    pub literal: bool,
    /// `grep -w`: whole-word matches.
    pub word: bool,
    /// `--include`-style whitelist globs (empty means "everything").
    pub globs: &'a [String],
    /// `--exclude`-style globs (applied as `!glob` overrides).
    pub excludes: &'a [String],
    /// Whether `.gitignore` / `.ignore` rules apply. Both the grep tool and
    /// the `pir grep` CLI honor them by default (rg's practical behavior);
    /// `pir grep --no-ignore` restores GNU grep's search-everything behavior.
    pub respect_ignore: bool,
    pub limit: usize,
    /// Lines of surrounding context per match (`rg --context N`), emitted as
    /// context lines around the matches.
    pub context: usize,
    pub abort: &'a AtomicBool,
}

/// Run the in-process ripgrep search (`rg --hidden --line-number` equivalent).
/// Returns the matches (capped at `limit`), whether the cap stopped the
/// search, and the files that were searched in walk order (needed for
/// `grep -c`, which reports a zero count for non-matching files).
#[cfg(feature = "cli")]
pub fn search_sync(
    request: SearchRequest<'_>,
) -> Result<(Vec<RawMatch>, bool, Vec<PathBuf>), String> {
    // The CLI keeps its previous unbounded-text behavior (it renders through
    // its own pipeline): no retained-byte budget here. It uses the same
    // parallel walker as the tool path, and `search_sync_impl` sorts the
    // matches and the searched-file list by path, so the rendered output is
    // deterministic (perf2: the sequential CLI was 3.3-4.3x slower than rg on
    // the repo and 64x slower with `--no-ignore` over a large ignored tree).
    let (matches, limit_reached, searched_files, _) = search_sync_impl(request, true, None, true)?;
    Ok((matches, limit_reached, searched_files))
}

/// Like [`search_sync`], but without collecting the per-file walk list. The
/// grep tool never reads it, so skipping it avoids one `PathBuf` allocation
/// per walked file. `max_match_bytes` bounds the retained match text: the
/// searcher stops (and reports `true` as the third result) instead of
/// accumulating whole lines without limit; the grep tool passes its display
/// collection budget so a broad search on long lines cannot balloon memory.
pub fn search_matches(
    request: SearchRequest<'_>,
    max_match_bytes: usize,
) -> Result<(Vec<RawMatch>, bool, bool), String> {
    let (matches, limit_reached, _, byte_limit_reached) =
        search_sync_impl(request, false, Some(max_match_bytes), true)?;
    Ok((matches, limit_reached, byte_limit_reached))
}

/// Test seam: run one bounded directory search and report
/// `(match_count, retained_text_bytes, byte_limit_reached)`.
///
/// Integration tests live in `tests/` (inline test modules are forbidden in
/// `src/`), so this keeps the shared byte budget directly
/// testable without exposing the search internals.
#[doc(hidden)]
pub fn search_budget_for_tests(
    root: &Path,
    pattern: &str,
    max_match_bytes: usize,
) -> Result<(usize, usize, bool), String> {
    let abort = AtomicBool::new(false);
    let request = SearchRequest {
        root,
        is_directory: true,
        pattern,
        ignore_case: false,
        literal: true,
        word: false,
        globs: &[],
        excludes: &[],
        respect_ignore: false,
        limit: 100_000,
        context: 0,
        abort: &abort,
    };
    let (matches, _limit_reached, byte_limit_reached) = search_matches(request, max_match_bytes)?;
    let retained = matches.iter().map(|found| found.line_text.len()).sum();
    Ok((matches.len(), retained, byte_limit_reached))
}

/// One `Searcher` with the documented settings. The type owns the per-file
/// read buffer and is not `Sync`, so every walker thread builds its own (the
/// sequential path builds one; the parallel path builds one per worker).
fn build_searcher(context: usize) -> grep_searcher::Searcher {
    let mut searcher_builder = grep_searcher::SearcherBuilder::new();
    searcher_builder
        .line_number(true)
        .binary_detection(grep_searcher::BinaryDetection::quit(b'\x00'));
    if context > 0 {
        // `rg --context N`: the surrounding lines arrive as context events,
        // so no matched file is ever re-read (upstream #11705).
        searcher_builder
            .before_context(context)
            .after_context(context);
    }
    searcher_builder.build()
}

/// Remember only the FIRST walk error: if no file turns out searchable, the
/// caller must see it instead of "No matches found".
fn record_first(slot: &Mutex<Option<String>>, message: String) {
    let mut slot = slot
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    if slot.is_none() {
        *slot = Some(message);
    }
}

/// `parallel` runs the directory walk on ripgrep's parallel walker (one
/// thread per logical CPU, one `Searcher` per thread) instead of the
/// single-threaded `Walk`: the grep tool's tree searches were dominated by
/// the serial walk (33.8 MB / 1494 files: 4.1 s serial vs 0.15 s parallel in
/// a debug build, measured), while `rg` itself has always walked in
/// parallel. The CLI path stays sequential because it renders one block per
/// file in walk order. Results collected by the parallel path are sorted by
/// `(path, line)` before returning, so repeated runs are byte-identical
/// instead of following thread scheduling.
fn search_sync_impl(
    request: SearchRequest<'_>,
    collect_searched: bool,
    max_match_bytes: Option<usize>,
    parallel: bool,
) -> Result<(Vec<RawMatch>, bool, Vec<PathBuf>, bool), String> {
    let SearchRequest {
        root,
        is_directory,
        pattern,
        ignore_case,
        literal,
        word,
        globs,
        excludes,
        respect_ignore,
        limit,
        context,
        abort,
    } = request;
    // Existence/permission guard: a missing or unreadable root must be a real
    // error, not an empty match set ("No matches found"). This mirrors the
    // metadata check the grep/ls tools perform before dispatching; the
    // standalone `pir grep` command validates too, but the engine is the last
    // line of defense (and the walker alone reports a missing root as a walk
    // error, which used to be discarded).
    std::fs::metadata(root).map_err(|error| match error.kind() {
        std::io::ErrorKind::NotFound => {
            format!("Path not found: {}", super::util::display_path(root))
        }
        _ => format!(
            "Cannot access '{}': {error}",
            super::util::display_path(root)
        ),
    })?;
    let matcher = grep_regex::RegexMatcherBuilder::new()
        .case_insensitive(ignore_case)
        .fixed_strings(literal)
        .word(word)
        .build(pattern)
        .map_err(|error| format!("Invalid search pattern: {error}"))?;
    // RUN-WIDE state: the sink below points every file's search at this one
    // state, so the limit, its trailing context and the retained-text budget
    // are totals rather than per-file allowances. The state is behind a Mutex
    // because the parallel walker searches several files at once; the lock is
    // taken per match event only (see `CollectSink`), so the line scanning
    // itself stays parallel.
    let state = Mutex::new(CandidateSet::new(
        candidate_bound(limit, context),
        max_match_bytes,
    ));
    let searched_files: Mutex<Vec<PathBuf>> = Mutex::new(Vec::new());
    let first_walk_error: Mutex<Option<String>> = Mutex::new(None);
    let first_search_error: Mutex<Option<String>> = Mutex::new(None);
    let searched_ok = AtomicUsize::new(0);
    // Set when a file's search reports a terminal stop (limit proof, byte
    // budget, abort): every walker thread sees it and quits, matching the
    // sequential loop's immediate `break`.
    let stop = AtomicBool::new(false);

    let search_file = |searcher: &mut grep_searcher::Searcher, path: &Path| -> bool {
        if collect_searched {
            searched_files
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .push(path.to_path_buf());
        }
        let mut sink = CollectSink {
            path,
            abort,
            state: &state,
        };
        // Read errors on a single file are recorded and skipped while other
        // files remain searchable (rg reports and moves on). If no file could
        // be searched, the caller gets the first error below.
        match searcher.search_path(&matcher, path, &mut sink) {
            Ok(()) => {
                searched_ok.fetch_add(1, Ordering::Relaxed);
            }
            Err(error) => {
                record_first(
                    &first_search_error,
                    format!(
                        "Failed to search '{}': {error}",
                        super::util::display_path(path)
                    ),
                );
            }
        }
        // The run-wide limit is decided AFTER the walk (deterministically),
        // so only an abort stops the walk early.
        let done = {
            let state = state
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            state.aborted
        };
        if done {
            stop.store(true, Ordering::SeqCst);
        }
        !done
    };

    if is_directory {
        // The shared walker/ignore policy (`walk_policy`): hidden files
        // searched, .gitignore/.ignore/.git/info/exclude honored even outside
        // a checkout, `.git` pruned, symlinks not followed.
        let mut builder = super::walk_policy::walk_builder(root, respect_ignore);
        if !globs.is_empty() || !excludes.is_empty() {
            let mut overrides = ignore::overrides::OverrideBuilder::new(root);
            for glob in globs {
                overrides
                    .add(glob)
                    .map_err(|error| format!("Invalid glob: {error}"))?;
            }
            for glob in excludes {
                overrides
                    .add(&format!("!{glob}"))
                    .map_err(|error| format!("Invalid glob: {error}"))?;
            }
            let overrides = overrides
                .build()
                .map_err(|error| format!("Invalid glob: {error}"))?;
            builder.overrides(overrides);
        }
        if parallel {
            let stop = &stop;
            let search_file = &search_file;
            let first_walk_error = &first_walk_error;
            builder.build_parallel().run(|| {
                let mut searcher = build_searcher(context);
                Box::new(move |result| {
                    if abort.load(Ordering::SeqCst) || stop.load(Ordering::SeqCst) {
                        return ignore::WalkState::Quit;
                    }
                    let entry = match result {
                        Ok(entry) => entry,
                        Err(error) => {
                            record_first(first_walk_error, error.to_string());
                            return ignore::WalkState::Continue;
                        }
                    };
                    if !entry
                        .file_type()
                        .is_some_and(|file_type| file_type.is_file())
                    {
                        return ignore::WalkState::Continue;
                    }
                    if search_file(&mut searcher, entry.path()) {
                        ignore::WalkState::Continue
                    } else {
                        ignore::WalkState::Quit
                    }
                })
            });
        } else {
            let mut searcher = build_searcher(context);
            for entry in builder.build() {
                if abort.load(Ordering::SeqCst) {
                    break;
                }
                let entry = match entry {
                    Ok(entry) => entry,
                    Err(error) => {
                        record_first(&first_walk_error, error.to_string());
                        continue;
                    }
                };
                if !entry
                    .file_type()
                    .is_some_and(|file_type| file_type.is_file())
                {
                    continue;
                }
                if !search_file(&mut searcher, entry.path()) {
                    break;
                }
            }
        }
    } else {
        let _ = globs; // A single-file search has nothing to filter.
        let _ = excludes;
        let mut searcher = build_searcher(context);
        let _ = search_file(&mut searcher, root);
    }
    let set = state
        .into_inner()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let mut searched_files = searched_files
        .into_inner()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    // An unreadable root/path (or a tree where every candidate failed) must
    // surface as an error: an empty result would falsely claim the pattern was
    // absent. Partial failures with at least one searched file stay
    // best-effort, like rg.
    if searched_ok.load(Ordering::Relaxed) == 0 {
        if let Some(error) = first_search_error
            .into_inner()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
        {
            return Err(error);
        }
        if let Some(error) = first_walk_error
            .into_inner()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
        {
            return Err(format!(
                "Failed to walk '{}': {error}",
                super::util::display_path(root)
            ));
        }
    }
    // Deterministic selection: sort the bounded candidates by `(path, line)`
    // and apply the limit / trailing window / byte-budget proof to THAT order,
    // so which matches survive never depends on the walk's scheduling
    // (rv-core-b). `searched_files` is the CLI's per-file seed order
    // (`-c`/`-l`), so it sorts too.
    let mut entries: Vec<RawMatch> = set
        .heap
        .into_iter()
        .map(|candidate| candidate.entry)
        .collect();
    entries.sort_by(|left, right| {
        left.path
            .cmp(&right.path)
            .then(left.line_number.cmp(&right.line_number))
            .then(left.is_context.cmp(&right.is_context))
    });
    let state = select_candidates(entries, context, limit, set.byte_limit_reached);
    if parallel {
        searched_files.sort();
    }
    Ok((
        state.matches,
        state.limit_reached,
        searched_files,
        state.byte_limit_reached,
    ))
}
