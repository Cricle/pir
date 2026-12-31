//! Interactive session picker for `-r/--resume`, built on the existing
//! [`pir::tui::selector::SelectList`] component (upstream
//! `cli/session-picker.ts` + `modes/interactive/components/session-selector.ts`).
//!
//! This is a standalone full-screen loop in the coding-agent layer so the
//! frozen `crates/pir-tui/src/**` components are consumed as-is. The management keys of
//! the upstream session selector are ported (upstream `SessionList`
//! handleInput, `session-selector.ts:540-646`): delete (`ctrl+d`), the
//! non-invasive delete alias (`ctrl+backspace`, only with an empty query),
//! rename (`ctrl+r` → inline input), sort-mode cycle (`ctrl+s`:
//! threaded → recent → relevance), path display toggle (`ctrl+p`), the
//! named-only filter toggle (`ctrl+n`), and the scope toggle (`Tab`:
//! current directory ↔ all sessions, `listAll`).

use std::io::Write;
use std::path::{Path, PathBuf};

use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{mpsc, Arc};

use crossterm::event::{Event, KeyCode, KeyEventKind};
use crossterm::terminal::{self, EnterAlternateScreen, LeaveAlternateScreen};

use pir_core::session_manager::search::{
    match_session_search, SessionSearchFields, SessionSearchQuery,
};
use pir_core::session_manager::{
    SessionSummary, SessionTailPage, DEFAULT_TAIL_PAGE_BYTES, DEFAULT_TAIL_PAGE_ENTRIES,
};

// The trash-first deletion lives in the engine now so the phone's saved-session
// delete and this picker share one implementation. Re-exporting keeps the
// historical `pir::tui::session_pick::*` paths (and tests) unchanged.
pub use pir_core::coding_agent::session_delete::{
    delete_session, delete_session_file, SessionDeleteMethod,
};

// `crate` re-exports used below.
use crate::dialogs::DialogKey;
use crate::editor::Editor;
use crate::terminal::is_text_input_key;
use crate::truncate_to_width;

/// Sort modes (upstream `SortMode`): threaded (parent-session tree, newest
/// subtree first), recent (flat, newest first), relevance (fuzzy score order
/// for the active query).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SortMode {
    Threaded,
    Recent,
    Relevance,
}

impl SortMode {
    /// Upstream cycle order: threaded → recent → relevance → threaded.
    pub fn next(self) -> Self {
        match self {
            SortMode::Threaded => SortMode::Recent,
            SortMode::Recent => SortMode::Relevance,
            SortMode::Relevance => SortMode::Threaded,
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            SortMode::Threaded => "Threaded",
            SortMode::Recent => "Recent",
            SortMode::Relevance => "Fuzzy",
        }
    }
}

/// One display row (upstream `SessionInfo`).
#[derive(Debug, Clone)]
pub struct SessionRow {
    pub path: PathBuf,
    pub id: String,
    pub cwd: String,
    pub name: Option<String>,
    pub first_message: String,
    /// Every user/assistant message's text joined with a space: the
    /// selector-search corpus (upstream `SessionInfo.allMessagesText`).
    pub all_messages_text: String,
    pub message_count: usize,
    /// Modified time in milliseconds since the epoch.
    pub modified_ms: u128,
    pub parent_session_path: Option<String>,
}

impl From<&SessionSummary> for SessionRow {
    fn from(summary: &SessionSummary) -> Self {
        Self {
            path: summary.path.clone(),
            id: summary.id.clone(),
            cwd: summary.cwd.clone(),
            name: summary.name.clone(),
            first_message: summary.first_message.clone(),
            all_messages_text: summary.all_messages_text.clone(),
            message_count: summary.message_count,
            modified_ms: summary
                .modified
                .duration_since(std::time::UNIX_EPOCH)
                .map(|duration| duration.as_millis())
                .unwrap_or(0),
            parent_session_path: summary.parent_session_path.clone(),
        }
    }
}

impl SessionRow {
    /// Whether the session carries a user-defined name (upstream
    /// `hasSessionName`).
    pub fn has_name(&self) -> bool {
        self.name
            .as_deref()
            .is_some_and(|name| !name.trim().is_empty())
    }
}

/// One flattened display node of the threaded tree (upstream
/// `FlatSessionNode`): the row index plus the tree-drawing metadata.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ThreadedNode {
    pub row: usize,
    pub depth: usize,
    pub is_last: bool,
    /// For each ancestor level, whether there are more siblings after it.
    pub ancestor_continues: Vec<bool>,
}

/// Build the threaded order (upstream `buildSessionTree` + `flattenSessionTree`
/// reduced to path indices): sessions whose `parent_session_path` points at
/// another listed session become its children; roots and subtrees sort by the
/// latest activity in the subtree, descending. Pure; unit-tested.
pub fn build_threaded_order(rows: &[SessionRow]) -> Vec<ThreadedNode> {
    build_threaded_order_with_work(rows).0
}

/// Same builder, with the number of precomputed `latest[]` lookups made by
/// sort comparators. Single lookups are a deterministic linearity oracle:
/// the old recursive comparator walked a subtree on every comparison.
#[doc(hidden)]
pub fn build_threaded_order_with_work(rows: &[SessionRow]) -> (Vec<ThreadedNode>, u64) {
    let work = std::sync::atomic::AtomicU64::new(0);
    // Node index by canonical path text.
    let index_by_path: std::collections::HashMap<String, usize> = rows
        .iter()
        .enumerate()
        .map(|(index, row)| (row.path.display().to_string(), index))
        .collect();
    let mut children: Vec<Vec<usize>> = vec![Vec::new(); rows.len()];
    let mut roots: Vec<usize> = Vec::new();
    for (index, row) in rows.iter().enumerate() {
        let parent = row
            .parent_session_path
            .as_ref()
            .and_then(|path| index_by_path.get(path.as_str()).copied());
        match parent {
            Some(parent) if parent != index => children[parent].push(index),
            _ => roots.push(index),
        }
    }
    // Latest activity per subtree (upstream `updateLatestActivity`). Compute
    // it ONCE bottom-up: the old comparator called this recursively for every
    // comparison, making a caterpillar tree (a fork chain with one leaf
    // sibling per level) quadratic. The postorder is iterative so deep trees
    // cannot overflow the stack.
    let mut latest: Vec<u128> = rows.iter().map(|row| row.modified_ms).collect();
    let mut postorder: Vec<usize> = Vec::with_capacity(rows.len());
    let mut seen = vec![false; rows.len()];
    let mut walk = roots.clone();
    for (index, was_seen) in seen.iter().enumerate() {
        if !was_seen {
            walk.push(index);
        }
    }
    while let Some(index) = walk.pop() {
        if seen[index] {
            continue;
        }
        seen[index] = true;
        postorder.push(index);
        for child in &children[index] {
            if !seen[*child] {
                walk.push(*child);
            }
        }
    }
    for index in postorder.iter().rev() {
        for child in &children[*index] {
            latest[*index] = latest[*index].max(latest[*child]);
        }
    }
    let mut order: Vec<ThreadedNode> = Vec::new();
    // Iterative pre-order so deep trees cannot blow the stack.
    let mut stack: Vec<(usize, usize, bool, Vec<bool>)> = Vec::new();
    roots.sort_by(|a, b| {
        work.fetch_add(2, std::sync::atomic::Ordering::Relaxed);
        latest[*b].cmp(&latest[*a])
    });
    for (position, root) in roots.iter().enumerate().rev() {
        stack.push((*root, 0, position + 1 == roots.len(), Vec::new()));
    }
    while let Some((index, depth, is_last, ancestor_continues)) = stack.pop() {
        order.push(ThreadedNode {
            row: index,
            depth,
            is_last,
            ancestor_continues: ancestor_continues.clone(),
        });
        let mut kids = children[index].clone();
        kids.sort_by(|a, b| {
            work.fetch_add(2, std::sync::atomic::Ordering::Relaxed);
            latest[*b].cmp(&latest[*a])
        });
        for (position, child) in kids.iter().enumerate().rev() {
            let child_is_last = position + 1 == kids.len();
            let mut continues = ancestor_continues.clone();
            if depth > 0 {
                continues.push(!is_last);
            }
            stack.push((*child, depth + 1, child_is_last, continues));
        }
    }
    (order, work.load(std::sync::atomic::Ordering::Relaxed))
}

/// Filter + order the rows for display (upstream `filterSessions` +
/// `filterAndSortSessions`): the named-only filter first, then the query, then
/// the sort mode. The query is the upstream selector search — whitespace
/// tokens (multi-word AND), `"quoted phrases"`, `re:<pattern>` regex, all
/// case-insensitive, matched against id/name/cwd and EVERY user/assistant
/// message (`session_manager::search`). Relevance order uses the upstream
/// lower-is-better score with newest-first as the tie-break.
/// Returns the display order of row indices. Pure; unit-tested.
pub fn filter_rows(
    rows: &[SessionRow],
    query: &str,
    sort_mode: SortMode,
    named_only: bool,
) -> Vec<usize> {
    let trimmed = query.trim();
    let parsed = SessionSearchQuery::parse(query);
    let scored = score_rows(rows, &parsed, trimmed.is_empty(), named_only);
    order_scored(rows, scored, sort_mode, trimmed.is_empty())
}

/// Score every row the query keeps, in listing order (the synchronous half of
/// [`filter_rows`]). The interactive picker's search worker runs this same
/// function on its own thread, one row at a time, so both paths share the
/// exact matching and filtering rules.
#[doc(hidden)]
pub fn score_rows(
    rows: &[SessionRow],
    parsed: &SessionSearchQuery,
    query_is_empty: bool,
    named_only: bool,
) -> Vec<(usize, f64)> {
    rows.iter()
        .enumerate()
        .filter(|(_, row)| !named_only || row.has_name())
        .filter_map(|(index, row)| {
            if query_is_empty {
                return Some((index, 0.0));
            }
            let fields = SessionSearchFields {
                id: &row.id,
                cwd: &row.cwd,
                name: row.name.as_deref(),
                all_messages_text: &row.all_messages_text,
            };
            match_session_search(&fields, parsed).map(|score| (index, score))
        })
        .collect()
}

/// Order scores for display (the sorting half of [`filter_rows`]).
///
/// The picker's worker delivers scores in completion order, so the input is
/// first normalised to listing order: every comparison below is a stable sort,
/// and `filter_rows` has always fed it listing-ordered scores. Normalising
/// here makes a streamed result sequence produce byte-identical row order to
/// the synchronous path (result parity is tested).
#[doc(hidden)]
pub fn order_scored(
    rows: &[SessionRow],
    mut scored: Vec<(usize, f64)>,
    sort_mode: SortMode,
    query_is_empty: bool,
) -> Vec<usize> {
    scored.sort_by_key(|entry| entry.0);
    match sort_mode {
        SortMode::Relevance if !query_is_empty => {
            // Lower score is better; ties break newest-first (upstream
            // `filterAndSortSessions` relevance mode).
            let mut scored = scored;
            scored.sort_by(|a, b| {
                a.1.partial_cmp(&b.1)
                    .unwrap_or(std::cmp::Ordering::Equal)
                    .then_with(|| rows[b.0].modified_ms.cmp(&rows[a.0].modified_ms))
            });
            scored.into_iter().map(|(index, _)| index).collect()
        }
        SortMode::Recent | SortMode::Relevance => {
            let mut indices: Vec<usize> = scored.into_iter().map(|(index, _)| index).collect();
            indices.sort_by(|a, b| rows[*b].modified_ms.cmp(&rows[*a].modified_ms));
            indices
        }
        SortMode::Threaded if query_is_empty => {
            let order = build_threaded_order(rows);
            let index_set: std::collections::HashSet<usize> =
                scored.into_iter().map(|(index, _)| index).collect();
            order
                .into_iter()
                .filter(|node| index_set.contains(&node.row))
                .map(|node| node.row)
                .collect()
        }
        SortMode::Threaded => {
            let mut indices: Vec<usize> = scored.into_iter().map(|(index, _)| index).collect();
            indices.sort_by(|a, b| rows[*b].modified_ms.cmp(&rows[*a].modified_ms));
            indices
        }
    }
}

// ---------------------------------------------------------------------------
// Off-thread search
// ---------------------------------------------------------------------------

/// One scoring request handed to the [`PickerSearch`] worker.
struct SearchRequest {
    generation: u64,
    rows: Arc<Vec<SessionRow>>,
    query: String,
    named_only: bool,
}

/// The picker state the worker was last asked about. Re-submitting only on a
/// real change keeps typing from queueing one request per repaint.
#[derive(Debug, Clone, PartialEq, Eq)]
struct RequestSignature {
    rows_len: usize,
    rows_stamp: u64,
    query: String,
    sort_mode: SortMode,
    named_only: bool,
    list_all: bool,
}

/// One streamed batch of scored rows from [`PickerSearch`].
///
/// `done` marks the final batch of its generation; every earlier batch carries
/// the rows matched so far, so the picker can paint provisional results while
/// a multi-second transcript is still being scanned.
#[doc(hidden)]
#[derive(Debug, Clone)]
pub struct SearchBatch {
    pub generation: u64,
    pub scored: Vec<(usize, f64)>,
    pub done: bool,
}

/// Off-thread session search for the picker.
///
/// The picker's first query must read and lowercase every listed transcript;
/// on a 100 MB session that is seconds of blocking work, and doing it on the
/// UI thread froze the picker for 6-13 s (measured) before the first repaint.
/// This worker runs the identical [`score_rows`] matching on its own thread and
/// streams batches back over a channel, so the UI keeps painting, partial
/// results appear as they are found, and the parent thread stays responsive.
///
/// The worker owns the search corpus caches for its lifetime (they are
/// thread-local), so successive keystrokes reuse the already-read and
/// lowercased transcripts instead of re-reading them. Dropping the handle stops
/// the worker (between rows) and releases that thread's caches.
#[doc(hidden)]
pub struct PickerSearch {
    /// `None` when the worker thread could not be spawned; callers then fall
    /// back to the synchronous `display_rows` path.
    requests: Option<mpsc::Sender<SearchRequest>>,
    batches: mpsc::Receiver<SearchBatch>,
    latest: Arc<AtomicU64>,
    stop: Arc<AtomicBool>,
    handle: Option<std::thread::JoinHandle<()>>,
    generation: u64,
    scored: Vec<(usize, f64)>,
    done: bool,
    version: u64,
    rows: Option<Arc<Vec<SessionRow>>>,
    rows_stamp: u64,
}

impl PickerSearch {
    /// Spawn the worker. Its thread blocks until the first request and owns
    /// the thread-local search caches from then on.
    pub fn new() -> Self {
        let (request_tx, request_rx) = mpsc::channel::<SearchRequest>();
        let (batch_tx, batch_rx) = mpsc::channel::<SearchBatch>();
        let latest = Arc::new(AtomicU64::new(0));
        let stop = Arc::new(AtomicBool::new(false));
        let handle = std::thread::Builder::new()
            .name("picker-search".to_owned())
            .spawn({
                let latest = Arc::clone(&latest);
                let stop = Arc::clone(&stop);
                move || search_worker(request_rx, batch_tx, latest, stop)
            })
            .ok();
        let requests = handle.as_ref().map(|_| request_tx);
        Self {
            requests,
            batches: batch_rx,
            latest,
            stop,
            handle,
            generation: 0,
            scored: Vec::new(),
            done: true,
            version: 0,
            rows: None,
            rows_stamp: 0,
        }
    }

    /// Whether the worker thread exists. When it does not, callers must keep
    /// using the synchronous path.
    pub fn available(&self) -> bool {
        self.requests.is_some()
    }

    /// Start scoring `rows` for `query`, superseding any in-flight request.
    /// Results for older generations are ignored by [`Self::drain`].
    pub fn submit(
        &mut self,
        rows: Arc<Vec<SessionRow>>,
        rows_stamp: u64,
        query: &str,
        named_only: bool,
    ) {
        self.generation = self.generation.wrapping_add(1);
        self.latest.store(self.generation, Ordering::Relaxed);
        self.scored.clear();
        self.done = self.requests.is_none();
        self.version = self.version.wrapping_add(1);
        self.rows_stamp = rows_stamp;
        self.rows = Some(Arc::clone(&rows));
        if let Some(requests) = &self.requests {
            // A disconnected worker cannot answer this generation; the done
            // flag above keeps the UI from waiting forever.
            if requests
                .send(SearchRequest {
                    generation: self.generation,
                    rows,
                    query: query.to_owned(),
                    named_only,
                })
                .is_err()
            {
                // The worker disappeared: fall back to the synchronous path
                // on the next iteration instead of showing an empty list.
                self.requests = None;
                self.done = true;
            }
        }
    }

    /// Abandon any pending search (the query was cleared). Keeps the worker
    /// alive so the next query reuses its warm corpus caches.
    pub fn cancel(&mut self) {
        self.generation = self.generation.wrapping_add(1);
        self.latest.store(self.generation, Ordering::Relaxed);
        self.scored.clear();
        self.done = true;
        self.version = self.version.wrapping_add(1);
        self.rows = None;
        self.rows_stamp = 0;
    }

    /// Apply every batch the worker has produced since the last call. Returns
    /// whether the visible result set advanced.
    pub fn drain(&mut self) -> bool {
        let mut advanced = false;
        loop {
            match self.batches.try_recv() {
                Ok(batch) => {
                    if batch.generation != self.generation {
                        continue;
                    }
                    self.scored.extend(batch.scored);
                    if batch.done {
                        self.done = true;
                    }
                    self.version = self.version.wrapping_add(1);
                    advanced = true;
                }
                Err(mpsc::TryRecvError::Empty) => break,
                Err(mpsc::TryRecvError::Disconnected) => {
                    // The worker is gone (panic or shutdown); never leave the
                    // UI waiting for a final batch that cannot arrive.
                    if !self.done {
                        self.done = true;
                        self.version = self.version.wrapping_add(1);
                        advanced = true;
                    }
                    break;
                }
            }
        }
        advanced
    }

    /// The display order of the results received so far.
    pub fn order(&self, rows: &[SessionRow], sort_mode: SortMode) -> Vec<usize> {
        order_scored(rows, self.scored.clone(), sort_mode, false)
    }

    pub fn is_done(&self) -> bool {
        self.done
    }

    /// Monotone counter of everything that changes the visible search result
    /// (a new request, a streamed batch, a cancellation). The picker's paint
    /// gate compares it so results repaint even when no input arrived.
    pub fn version(&self) -> u64 {
        self.version
    }

    pub fn rows(&self) -> Option<&Arc<Vec<SessionRow>>> {
        self.rows.as_ref()
    }

    pub fn rows_stamp(&self) -> u64 {
        self.rows_stamp
    }

    /// Stop the worker and wait for it to exit (tests use this to assert the
    /// thread's caches are gone deterministically). Production drops the
    /// handle instead: joining could stall the picker's return behind one
    /// in-flight transcript scan.
    #[doc(hidden)]
    pub fn shutdown_blocking(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        self.requests.take();
        if let Some(handle) = self.handle.take() {
            let _ = handle.join();
        }
    }
}

impl Drop for PickerSearch {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        // Closing the request channel wakes a worker blocked in `recv`; a
        // worker in the middle of a row notices `stop` at the next row.
        self.requests.take();
        // Detached on purpose: the caller expects the terminal back and the
        // resumed session to start immediately. A scan still in flight exits
        // on its own and releases its thread-local corpora then.
        self.handle.take();
    }
}

impl Default for PickerSearch {
    fn default() -> Self {
        Self::new()
    }
}

/// Worker loop: coalesce superseded keystrokes, score each row, stream batches.
fn search_worker(
    requests: mpsc::Receiver<SearchRequest>,
    batches: mpsc::Sender<SearchBatch>,
    latest: Arc<AtomicU64>,
    stop: Arc<AtomicBool>,
) {
    /// Cap the per-batch row count so a large listing cannot build one huge
    /// vector before the UI hears anything.
    const FLUSH_ROWS: usize = 16;
    /// Flush often enough that a single slow corpus still yields its result
    /// promptly, but not once per row for large listings.
    const FLUSH_INTERVAL: std::time::Duration = std::time::Duration::from_millis(25);

    while let Ok(mut request) = requests.recv() {
        if stop.load(Ordering::Relaxed) {
            break;
        }
        // Only the newest queued request can still be current: a user typing
        // during a slow scan must not queue one full corpus pass per keystroke.
        while let Ok(next) = requests.try_recv() {
            request = next;
        }
        let parsed = SessionSearchQuery::parse(&request.query);
        let mut batch: Vec<(usize, f64)> = Vec::new();
        let mut last_flush = std::time::Instant::now();
        let mut cancelled = false;
        for (index, row) in request.rows.iter().enumerate() {
            if stop.load(Ordering::Relaxed) || latest.load(Ordering::Relaxed) != request.generation
            {
                cancelled = true;
                break;
            }
            if request.named_only && !row.has_name() {
                continue;
            }
            let fields = SessionSearchFields {
                id: &row.id,
                cwd: &row.cwd,
                name: row.name.as_deref(),
                all_messages_text: &row.all_messages_text,
            };
            if let Some(score) = match_session_search(&fields, &parsed) {
                batch.push((index, score));
            }
            let due = batch.len() >= FLUSH_ROWS
                || (!batch.is_empty() && last_flush.elapsed() >= FLUSH_INTERVAL);
            if due {
                if batches
                    .send(SearchBatch {
                        generation: request.generation,
                        scored: std::mem::take(&mut batch),
                        done: false,
                    })
                    .is_err()
                {
                    return;
                }
                last_flush = std::time::Instant::now();
            }
        }
        if cancelled {
            continue;
        }
        if batches
            .send(SearchBatch {
                generation: request.generation,
                scored: batch,
                done: true,
            })
            .is_err()
        {
            return;
        }
    }
    // A detached worker may outlive the picker for one in-flight transcript;
    // release the corpora here instead of waiting for TLS teardown.
    pir_core::session_manager::search::release_session_search_caches();
}

/// The tree-drawing prefix for a threaded node (upstream `buildTreePrefix`).
pub fn tree_prefix(node: &ThreadedNode) -> String {
    if node.depth == 0 {
        return String::new();
    }
    let mut prefix = String::new();
    for continues in &node.ancestor_continues {
        prefix.push_str(if *continues { "│  " } else { "   " });
    }
    prefix.push_str(if node.is_last { "└─ " } else { "├─ " });
    prefix
}

/// Relative session age (upstream `formatSessionDate`).
pub fn format_session_age(modified_ms: u128, now_ms: u128) -> String {
    let diff = now_ms.saturating_sub(modified_ms);
    let minutes = diff / 60_000;
    if minutes < 1 {
        return "now".to_string();
    }
    if minutes < 60 {
        return format!("{minutes}m");
    }
    let hours = minutes / 60;
    if hours < 24 {
        return format!("{hours}h");
    }
    let days = hours / 24;
    if days < 7 {
        return format!("{days}d");
    }
    if days < 30 {
        return format!("{}w", days / 7);
    }
    if days < 365 {
        return format!("{}mo", days / 30);
    }
    format!("{}y", days / 365)
}

/// Shorten an absolute path under the home directory to `~/…` (upstream
/// `shortenPath`).
pub fn shorten_path(path: &str, home: Option<&str>) -> String {
    let Some(home) = home else {
        return path.to_string();
    };
    if home.is_empty() {
        return path.to_string();
    }
    match path.strip_prefix(home) {
        Some(rest) if rest.starts_with('\\') || rest.starts_with('/') => {
            format!("~{rest}")
        }
        Some("") => "~".to_string(),
        _ => path.to_string(),
    }
}

/// Append a display name to the session file (upstream `renameSession` →
/// `mgr.appendSessionInfo(next)`), after proving the target really is a
/// readable pi session file. A blank name is the upstream no-op.
pub fn rename_session(path: &Path, name: &str) -> Result<(), String> {
    let next = name.trim();
    if next.is_empty() {
        return Ok(());
    }
    if !path.is_file() {
        return Err(format!("session file not found: {}", path.display()));
    }
    // A rename only APPENDS a `session_info` entry, so the tail-first reader
    // (which also validates the file's header) is enough; a huge session's
    // whole history is not parsed just to append one line.
    let mut manager = pir_core::coding_agent::session_resolve::open_session_tail_first(path)
        .map_err(|error| format!("cannot read session file {}: {error}", path.display()))?;
    manager
        .append_session_info(next)
        .map_err(|error| format!("cannot rename session {}: {error}", path.display()))?;
    Ok(())
}

/// The newest stored display name for `path`, read through the bounded tail
/// page (the rename input's upstream "current name" prefill).
pub fn stored_session_name(path: &Path) -> Option<String> {
    let page = SessionTailPage::open(path, DEFAULT_TAIL_PAGE_BYTES, DEFAULT_TAIL_PAGE_ENTRIES)
        .ok()
        .flatten()?;
    page.session_name()
}

/// Scope-aware picker (upstream `session-selector.ts`): Tab switches the list
/// between the current-directory sessions and all sessions (`listAll`,
/// session-selector.ts:559-564).
pub fn pick_session_with_all(
    scoped: &[SessionSummary],
    all: &[SessionSummary],
) -> Option<std::path::PathBuf> {
    // TUI callers already own a terminal; a failure to enter the picker is
    // indistinguishable from a cancel there, so keep the historical shape.
    pick_session_with_all_checked(scoped, all).ok().flatten()
}

/// [`pick_session_with_all`] that distinguishes "the user cancelled" from
/// "the picker cannot run in this environment". The CLI `-r/--resume` path
/// uses this so a non-TTY invocation (for example `pir interactive -r` with
/// piped stdin) reports a diagnostic and a non-zero exit instead of silently
/// exiting 0 as if the user had pressed Esc.
pub fn pick_session_with_all_checked(
    scoped: &[SessionSummary],
    all: &[SessionSummary],
) -> Result<Option<std::path::PathBuf>, String> {
    pick_session_with_all_checked_protected(scoped, all, None)
}

/// Picker variant that refuses deletion of the active session file.
pub fn pick_session_with_all_protected(
    scoped: &[SessionSummary],
    all: &[SessionSummary],
    protected_path: Option<&str>,
) -> Option<std::path::PathBuf> {
    pick_session_with_all_checked_protected(scoped, all, protected_path)
        .ok()
        .flatten()
}

/// [`pick_session_with_all_checked`] with an optional path that cannot be
/// deleted while it is attached to the live TUI.
pub fn pick_session_with_all_checked_protected(
    scoped: &[SessionSummary],
    all: &[SessionSummary],
    protected_path: Option<&str>,
) -> Result<Option<std::path::PathBuf>, String> {
    pick_session_with_all_checked_protected_with(scoped, all, protected_path, None)
}

/// [`pick_session_with_all_checked_protected`] that resolves its keys through
/// the live keybinding map: the picker is a windowed list, so
/// `tui.select.up`/`down`/`pageUp`/`pageDown`/`confirm`/`cancel` and the
/// `app.session.*` selector ids drive it, and a settings override moves them.
/// `None` keeps the registered defaults.
pub fn pick_session_with_all_checked_protected_with(
    scoped: &[SessionSummary],
    all: &[SessionSummary],
    protected_path: Option<&str>,
    keybindings: Option<&crate::keybindings::Keybindings>,
) -> Result<Option<std::path::PathBuf>, String> {
    use std::io::IsTerminal;

    let scoped_rows: Vec<SessionRow> = scoped.iter().map(SessionRow::from).collect();
    let all_rows: Vec<SessionRow> = all.iter().map(SessionRow::from).collect();
    if scoped_rows.is_empty() && all_rows.is_empty() {
        return Ok(None);
    }
    let mut state =
        PickerState::with_all_protected(scoped_rows, all_rows, protected_path.map(PathBuf::from));

    if !std::io::stdin().is_terminal() || !std::io::stdout().is_terminal() {
        return Err(
            "the session picker needs an interactive terminal; pass --session <path> or \
             use a non-interactive mode to resume without a prompt"
                .to_owned(),
        );
    }
    if terminal::enable_raw_mode().is_err() {
        return Err("cannot enable raw terminal mode for the session picker".to_owned());
    }
    let mut screen_entered = false;
    if crossterm::execute!(std::io::stdout(), EnterAlternateScreen).is_ok() {
        screen_entered = true;
    }
    let default_keybindings;
    let kb = match keybindings {
        Some(kb) => kb,
        None => {
            default_keybindings = crate::keybindings::Keybindings::new();
            &default_keybindings
        }
    };
    let result = picker_loop(&mut state, kb);
    // The picker is done with its corpus caches (the raw transcripts it
    // streamed from listing descriptors and their lowercased views). They are
    // thread-local to the calling thread, which goes on to host the resumed
    // session, so leaving them resident both wastes hundreds of MiB and pins
    // the transcripts for the life of the process.
    release_picker_search_caches();
    let _ = crossterm::execute!(std::io::stdout(), LeaveAlternateScreen);
    let _ = terminal::disable_raw_mode();
    if screen_entered {
        let _ = std::io::stdout().flush();
    }
    Ok(result)
}

/// Release the search corpora a closed picker may have built on the calling
/// thread. Kept as the picker's named exit hook so the regression test asserts
/// exactly what [`pick_session_with_all_checked_protected`] runs on return.
#[doc(hidden)]
pub fn release_picker_search_caches() {
    pir_core::session_manager::search::release_session_search_caches();
}

/// Inline rename editor state for both the full-screen picker and the
/// `/sessions` overlay (upstream `SessionSelectorComponent.mode == "rename"`).
/// Wraps the dialogs' [`Editor`] so Home/End/arrow/word editing matches the
/// shared line editor instead of the old append/pop-only buffer.
pub struct RenameState {
    path: PathBuf,
    editor: Editor,
}

/// Key handling outcome for [`apply_rename_key`](RenameState::apply_rename_key).
#[doc(hidden)]
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RenameKeyOutcome {
    None,
    Submit(String),
    Cancel,
}

impl RenameState {
    /// Begin renaming `path`, prefilled with `initial` (cursor at end). A
    /// rename is a single line: any newline in the prefill is dropped.
    pub fn new(path: PathBuf, initial: &str) -> Self {
        let editor = Editor::new();
        let single_line = initial.split('\n').next().unwrap_or("").to_owned();
        editor.set_text(&single_line);
        Self { path, editor }
    }

    pub fn path(&self) -> &PathBuf {
        &self.path
    }

    /// The current buffer text (possibly multi-line after a paste). Callers
    /// sanitize to a single line before persisting.
    pub fn text(&self) -> String {
        self.editor.get_text()
    }

    #[doc(hidden)]
    pub fn editor(&self) -> &Editor {
        &self.editor
    }

    /// Apply one dialog key. `Esc` cancels, `Enter` submits the trimmed value,
    /// everything else is routed through the shared `Editor` keymap (the same
    /// mapping the dialogs use).
    #[doc(hidden)]
    pub fn apply_rename_key(&mut self, key: DialogKey) -> RenameKeyOutcome {
        match key {
            DialogKey::Esc => return RenameKeyOutcome::Cancel,
            DialogKey::Enter => return RenameKeyOutcome::Submit(self.editor.get_text()),
            DialogKey::Left => self.editor.move_cursor_left(),
            DialogKey::Right => self.editor.move_cursor_right(),
            DialogKey::Backspace => self.editor.backspace(),
            DialogKey::Char(c) => self.editor.insert_text(&c.to_string()),
            DialogKey::Home => self.editor.move_cursor_home(),
            DialogKey::End => self.editor.move_cursor_end(),
            DialogKey::Delete => self.editor.delete_char_forward(),
            DialogKey::WordLeft => self.editor.move_word_left(),
            DialogKey::WordRight => self.editor.move_word_right(),
            DialogKey::DeleteWordBackward => self.editor.delete_word_backward(),
            DialogKey::DeleteWordForward => self.editor.delete_word_forward(),
            DialogKey::DeleteToLineStart => self.editor.delete_to_line_start(),
            DialogKey::DeleteToLineEnd => self.editor.delete_to_line_end(),
            DialogKey::Undo => self.editor.undo(),
            DialogKey::Yank => self.editor.yank(),
            DialogKey::YankPop => self.editor.yank_pop(),
            _ => {}
        }
        RenameKeyOutcome::None
    }
}

/// One key press resolved for the full-screen session picker.
///
/// The picker is a windowed list, so its keys are the registered ids: the
/// generic selection family (`tui.select.up`/`down`/`pageUp`/`pageDown`/
/// `confirm`/`cancel`) and the `app.session.*` selector ids, with the
/// picker-only editing keys (Tab scope toggle, filter backspace/typing) as the
/// fallback. Public because it is the REAL routing [`picker_loop`] dispatches
/// on — the wiring tests call it directly, so an override that moves a key
/// cannot pass the test while the live picker still uses the old chord.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SessionPickerKey {
    Up,
    Down,
    PageUp,
    PageDown,
    Confirm,
    Cancel,
    /// An `app.session.*` selector action (sort/filter/path/rename/delete).
    Manage(crate::terminal::SessionsKeyAction),
    /// Tab: current-directory <-> all-sessions scope toggle (picker-only).
    Scope,
    Backspace,
    Char(char),
    Ignore,
}

/// Resolve one key press for the session picker (see [`SessionPickerKey`]).
pub fn session_picker_key(
    kb: &crate::keybindings::Keybindings,
    key: &crossterm::event::KeyEvent,
) -> SessionPickerKey {
    use crate::keybindings::SelectKey;
    match kb.select_action(pir_keymap::KeyScope::SessionPicker.chain(), key) {
        Some(SelectKey::Up) => return SessionPickerKey::Up,
        Some(SelectKey::Down) => return SessionPickerKey::Down,
        Some(SelectKey::PageUp) => return SessionPickerKey::PageUp,
        Some(SelectKey::PageDown) => return SessionPickerKey::PageDown,
        Some(SelectKey::Confirm) => return SessionPickerKey::Confirm,
        Some(SelectKey::Cancel) => return SessionPickerKey::Cancel,
        None => {}
    }
    if let Some(action) = crate::terminal::sessions_key_action(kb, key) {
        return SessionPickerKey::Manage(action);
    }
    match key.code {
        // Scope toggle (upstream `session-selector.ts:559-564`, listAll): a
        // picker-only key with no upstream id.
        crossterm::event::KeyCode::Tab => SessionPickerKey::Scope,
        crossterm::event::KeyCode::Backspace => SessionPickerKey::Backspace,
        crossterm::event::KeyCode::Char(character) if is_text_input_key(key) => {
            SessionPickerKey::Char(character)
        }
        _ => SessionPickerKey::Ignore,
    }
}

/// The mutable picker interaction state (upstream `SessionList` +
/// `SessionSelectorHeader` fields).
pub struct PickerState {
    /// The current-directory session rows (the default scope).
    pub rows: Vec<SessionRow>,
    /// The all-sessions rows (upstream `listAll` scope; equal to `rows` for
    /// single-list callers).
    pub all_rows: Vec<SessionRow>,
    /// Whether the all-sessions list is active (Tab toggles).
    pub list_all: bool,
    pub query: String,
    pub sort_mode: SortMode,
    pub named_only: bool,
    pub show_path: bool,
    /// Highlighted position in the display order.
    pub selected: usize,
    /// Session awaiting delete confirmation (upstream
    /// `confirmingDeletePath`).
    pub confirm_delete: Option<PathBuf>,
    /// Active rename input (upstream `mode == "rename"`).
    pub rename: Option<RenameState>,
    /// Transient status line + whether it is an error.
    pub status: Option<(String, bool)>,
    /// A live session path that must not be deleted from this picker.
    protected_path: Option<PathBuf>,
}

impl PickerState {
    pub fn new(rows: Vec<SessionRow>) -> Self {
        Self::with_all(rows.clone(), rows)
    }

    /// Both scopes up front: the current-directory rows and the full list
    /// (upstream session-selector `listAll`).
    pub fn with_all(scoped: Vec<SessionRow>, all: Vec<SessionRow>) -> Self {
        Self::with_all_protected(scoped, all, None)
    }

    pub fn with_all_protected(
        scoped: Vec<SessionRow>,
        all: Vec<SessionRow>,
        protected_path: Option<PathBuf>,
    ) -> Self {
        Self {
            rows: scoped,
            all_rows: all,
            list_all: false,
            query: String::new(),
            sort_mode: SortMode::Threaded,
            named_only: false,
            show_path: false,
            selected: 0,
            confirm_delete: None,
            rename: None,
            status: None,
            protected_path,
        }
    }

    /// The rows of the active scope (current directory vs all sessions).
    fn active_rows(&self) -> &Vec<SessionRow> {
        if self.list_all {
            &self.all_rows
        } else {
            &self.rows
        }
    }

    /// Call after a search-input key changed `query`. A non-empty changed
    /// query selects the top (best-match) row; cursor keys leave the query
    /// unchanged and keep the highlight (upstream
    /// `session-selector.ts::handleSearchInput`). Clearing the query does
    /// NOT reset — the user may be backing out of a filter.
    pub fn note_query_changed(&mut self, previous: &str) {
        if self.query != previous && !self.query.trim().is_empty() {
            self.selected = 0;
        }
    }

    /// Toggle the scope (upstream Tab → `listAll`): the display rebuilds from
    /// the other list and the highlight restarts at the top.
    pub fn toggle_list_all(&mut self) {
        self.list_all = !self.list_all;
        self.selected = 0;
    }

    /// Toggle the named-only filter (upstream `app.session.toggleNamedFilter`).
    pub fn toggle_named_filter(&mut self) {
        self.named_only = !self.named_only;
    }

    /// Cycle the sort mode (upstream `app.session.toggleSort`).
    pub fn cycle_sort_mode(&mut self) {
        self.sort_mode = self.sort_mode.next();
    }

    /// Toggle the session-path display (upstream `app.session.togglePath`).
    pub fn toggle_path(&mut self) {
        self.show_path = !self.show_path;
    }

    /// Start delete confirmation for the selected session (upstream
    /// `startDeleteConfirmationForSelectedSession`). `selected` is the path
    /// of the highlighted row; `Ok` rows only.
    pub fn start_delete_confirm(&mut self, selected: Option<PathBuf>) -> Result<(), String> {
        let Some(path) = selected else {
            return Ok(());
        };
        self.confirm_delete = Some(path);
        Ok(())
    }

    /// Apply the rename through the session manager (upstream
    /// `renameSession` → `mgr.appendSessionInfo(next)`) and refresh the row
    /// in both scope lists.
    pub fn apply_rename(&mut self, path: &PathBuf, next_name: &str) -> Result<(), String> {
        let next = next_name.trim();
        if next.is_empty() {
            return Ok(());
        }
        rename_session(path, next)?;
        for row in self.rows.iter_mut().chain(self.all_rows.iter_mut()) {
            if &row.path == path {
                row.name = Some(next.to_string());
            }
        }
        Ok(())
    }

    /// Delete the confirmed session file and drop its row from both scope
    /// lists (upstream `onDeleteSession` → `deleteSessionFile`).
    pub fn apply_delete(&mut self, path: &PathBuf) -> Result<SessionDeleteMethod, String> {
        if self.protected_path.as_ref() == Some(path) {
            return Err(
                "The active session cannot be deleted; switch to another tab first".to_owned(),
            );
        }
        let method = delete_session(path)?;
        self.rows.retain(|row| &row.path != path);
        self.all_rows.retain(|row| &row.path != path);
        Ok(method)
    }
}

/// One display row: the backing row index plus its threaded-tree metadata
/// when the threaded sort is active.
#[doc(hidden)]
#[derive(Debug, Clone)]
pub struct DisplayRow {
    #[doc(hidden)]
    pub row: usize,
    #[doc(hidden)]
    pub node: Option<ThreadedNode>,
}

/// Everything `render` reads, in a cheap comparable form.
///
/// The picker loop re-renders after a 100 ms poll that found no input; without
/// a key the state cannot change, yet the previous shape rebuilt the display
/// list and cleared + repainted the whole screen every idle tick (at 5000
/// sessions that was 1.2 ms of `display_rows` plus a full-screen `Clear(All)`
/// ten times a second, and the clear flashes on terminals that render it
/// asynchronously). Comparing this key skips that work.
///
/// It covers every field `render`/`display_rows` read for the ORDER and the
/// TEXT of the rows. The wall-clock age column is deliberately excluded: it
/// changes on a one-second granularity, and repainting for it on every tick is
/// the cost this cache exists to avoid — the age refreshes on the next key or
/// status expiry, and `format_session_age` buckets coarsely enough that a
/// stationary picker's ages stay correct for the (interactive) durations the
/// picker is on screen.
#[doc(hidden)]
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PaintKey {
    list_all: bool,
    query: String,
    sort_mode: SortMode,
    named_only: bool,
    show_path: bool,
    selected: usize,
    confirm_delete: Option<std::path::PathBuf>,
    rename: Option<(std::path::PathBuf, String, usize)>,
    status: Option<(String, bool)>,
    /// Active list length, and a checksum of the per-row text + modified
    /// times: the rows are immutable for the picker's lifetime except for
    /// delete (which moves the length) and rename/reload (which move a
    /// name's BYTES or a timestamp). Hashing the names rather than their
    /// lengths keeps an equal-length rename visible; `modified_ms` is mixed
    /// in because a reload can replace the list with same-shaped rows.
    rows_len: usize,
    rows_stamp: u64,
    width: usize,
}

impl PickerState {
    /// The render inputs of the current state (see [`PaintKey`]).
    #[doc(hidden)]
    pub fn paint_key(&self, width: usize) -> PaintKey {
        use std::hash::{Hash as _, Hasher as _};
        let rows = self.active_rows();
        let mut hasher = std::collections::hash_map::DefaultHasher::new();
        for row in rows {
            row.name.hash(&mut hasher);
            row.modified_ms.hash(&mut hasher);
        }
        PaintKey {
            list_all: self.list_all,
            query: self.query.clone(),
            sort_mode: self.sort_mode,
            named_only: self.named_only,
            show_path: self.show_path,
            selected: self.selected,
            confirm_delete: self.confirm_delete.clone(),
            rename: self.rename.as_ref().map(|state| {
                let snapshot = state.editor().state_snapshot();
                (
                    state.path().clone(),
                    state.text(),
                    snapshot.cursor_line * 1_000_000 + snapshot.cursor_col,
                )
            }),
            status: self.status.clone(),
            rows_len: rows.len(),
            rows_stamp: hasher.finish(),
            width,
        }
    }
}

/// The display order for the current query/sort/filter state (upstream
/// `filterSessions`), built from the active scope list.
///
/// The default sort is [`SortMode::Threaded`] with an empty query, which is
/// exactly the state of the FIRST paint and of a plain Down/PageDown key. The
/// threaded order IS the display order, so this builds the node list once and
/// attaches each node to its row positionally — the previous shape rebuilt the
/// tree a second time after `filter_rows` had already built it and then
/// located every row's node with a linear scan (two O(n log n) builds and one
/// O(n²) lookup per render: at 5000 sessions every keystroke paid ~50 ms of
/// pure bookkeeping). The named-only filter is applied to the same nodes, in
/// the same order, so the rendered rows are byte-identical.
#[doc(hidden)]
pub fn display_rows(state: &PickerState) -> Vec<DisplayRow> {
    let rows = state.active_rows();
    let threaded = state.sort_mode == SortMode::Threaded && state.query.trim().is_empty();
    if !threaded {
        return filter_rows(rows, &state.query, state.sort_mode, state.named_only)
            .into_iter()
            .map(|row| DisplayRow { row, node: None })
            .collect();
    }
    build_threaded_order(rows)
        .into_iter()
        .filter(|node| !state.named_only || rows[node.row].has_name())
        .map(|node| DisplayRow {
            row: node.row,
            node: Some(node),
        })
        .collect()
}

/// The highlighted session path (or `None` on an empty list).
fn selected_path(state: &PickerState, display: &[DisplayRow]) -> Option<PathBuf> {
    display
        .get(state.selected)
        .map(|entry| state.active_rows()[entry.row].path.clone())
}

/// Clamp the selection after any list change (upstream `filterSessions`).
fn clamp_selection(state: &mut PickerState, display: &[DisplayRow]) {
    let last = display.len().saturating_sub(1);
    state.selected = state.selected.min(last);
}

/// Input/render loop, split out for clarity; `Ok(path)` = selection. Every
/// list key resolves through `kb` (the live map when the TUI owns the picker).
fn picker_loop(
    state: &mut PickerState,
    kb: &crate::keybindings::Keybindings,
) -> Option<std::path::PathBuf> {
    let mut status_at: Option<std::time::Instant> = None;
    // What the screen currently shows. `None` forces the first paint. The loop
    // polls on a 100 ms tick even when no key arrived, and rebuilding the
    // display list plus a `Clear(All)` repaint on every idle tick was pure
    // waste (1.2 ms at 5000 sessions, ten times a second) — and a visible
    // flash on terminals that paint the clear asynchronously. The search
    // result version is part of the gate: worker batches arrive with no input.
    let mut painted: Option<(PaintKey, u64)> = None;
    // The display order the last paint used. Kept so the key handler can
    // resolve the highlighted path without rebuilding the list.
    let mut display: Vec<DisplayRow> = Vec::new();
    // Off-thread first-query scan: a 100 MB transcript must not block the key
    // that requests it (measured 6-13 s before this worker existed).
    let mut search = PickerSearch::new();
    // The exact state the worker was last asked about, so a Submitted request
    // is not repeated on every repaint and every keystroke supersedes once.
    let mut requested: Option<RequestSignature> = None;
    loop {
        // Worker batches are invisible to `paint_key`; applying them first
        // lets the gate below repaint for results without any input event.
        let _advanced = search.drain();
        if let Some(at) = status_at {
            if at.elapsed() > std::time::Duration::from_secs(2) {
                state.status = None;
                status_at = None;
            }
        }
        let width = crossterm::terminal::size()
            .map(|(columns, _)| columns as usize)
            .unwrap_or(FALLBACK_WIDTH);
        let key = state.paint_key(width);
        let query_active = !state.query.trim().is_empty();
        let async_search = query_active && search.available();
        if async_search {
            let signature = RequestSignature {
                rows_len: key.rows_len,
                rows_stamp: key.rows_stamp,
                query: state.query.clone(),
                sort_mode: state.sort_mode,
                named_only: state.named_only,
                list_all: state.list_all,
            };
            if requested.as_ref() != Some(&signature) {
                // Reuse the snapshot while the rows are unchanged (typing
                // must not clone 5000 rows per keystroke); a delete/rename
                // moves the stamp and forces a fresh one.
                let rows = match search.rows() {
                    Some(rows) if search.rows_stamp() == signature.rows_stamp => Arc::clone(rows),
                    _ => Arc::new(state.active_rows().clone()),
                };
                search.submit(rows, signature.rows_stamp, &state.query, state.named_only);
                requested = Some(signature);
            }
        } else if requested.take().is_some() {
            // The query was cleared (or there is no worker fallback): drop
            // pending results, keep the worker's warm caches for a re-query.
            search.cancel();
        }
        let searching = async_search && !search.is_done();
        if painted.as_ref().is_none_or(|(painted_key, painted_seq)| {
            painted_key != &key || *painted_seq != search.version()
        }) {
            display = if async_search {
                // Provisional results stream in; `order` applies the same
                // stable sorting the synchronous `filter_rows` uses, so the
                // final batch yields the identical order.
                search
                    .order(state.active_rows(), state.sort_mode)
                    .into_iter()
                    .map(|row| DisplayRow { row, node: None })
                    .collect()
            } else {
                display_rows(state)
            };
            clamp_selection(state, &display);
            render(state, &display, width, searching);
            // The clamp mutates the selection, so key the next comparison off
            // the state actually painted.
            painted = Some((state.paint_key(width), search.version()));
        }
        let selected = selected_path(state, &display);
        // While results are streaming, poll briskly so they reach the screen
        // promptly; otherwise keep the ten-ticks-per-second idle cadence.
        let tick = if searching {
            std::time::Duration::from_millis(20)
        } else {
            std::time::Duration::from_millis(100)
        };
        if !crossterm::event::poll(tick).unwrap_or(false) {
            continue;
        }
        match crossterm::event::read() {
            Err(_) => return None,
            Ok(Event::Key(key)) if key.kind == KeyEventKind::Press => {
                // Delete confirmation intercepts every key (upstream
                // `session-selector.ts:544-557`).
                let select = kb.select_action(pir_keymap::KeyScope::SessionPicker.chain(), &key);
                if state.confirm_delete.is_some() {
                    match select {
                        Some(crate::keybindings::SelectKey::Confirm) => {
                            if let Some(path) = state.confirm_delete.take() {
                                match state.apply_delete(&path) {
                                    Ok(method) => {
                                        state.status =
                                            Some((method.status_message().to_string(), false));
                                        status_at = Some(std::time::Instant::now());
                                    }
                                    Err(error) => {
                                        state.status =
                                            Some((format!("Failed to delete: {error}"), true));
                                        status_at = Some(std::time::Instant::now());
                                    }
                                }
                            }
                        }
                        Some(crate::keybindings::SelectKey::Cancel) => {
                            state.confirm_delete = None;
                        }
                        _ => {}
                    }
                    continue;
                }
                // Rename input intercepts every key (upstream `mode ==
                // "rename"`). Ctrl+C keeps its picker-wide "quit" meaning;
                // everything else goes through the shared dialog keymap.
                if state.rename.is_some() {
                    if select == Some(crate::keybindings::SelectKey::Cancel)
                        && key.code != KeyCode::Esc
                    {
                        // The non-Escape cancel shape (ctrl+c by default) keeps
                        // its picker-wide quit meaning while renaming.
                        clear();
                        return None;
                    }
                    if let Some(dialog_key) = crate::dialogs::dialog_key_from_event(kb, &key, false)
                    {
                        let outcome = state
                            .rename
                            .as_mut()
                            .map(|rename| rename.apply_rename_key(dialog_key));
                        match outcome {
                            Some(RenameKeyOutcome::Submit(buffer)) => {
                                // The `as_mut()` borrow above ended and Submit
                                // came from that same state, so the take is
                                // present; keep the no-op branch infallible.
                                if let Some(path) =
                                    state.rename.take().map(|rename| rename.path().clone())
                                {
                                    match state.apply_rename(&path, &buffer) {
                                        Ok(()) => {
                                            state.status =
                                                Some(("Session renamed".to_string(), false));
                                        }
                                        Err(error) => {
                                            state.status =
                                                Some((format!("Rename failed: {error}"), true));
                                        }
                                    }
                                    status_at = Some(std::time::Instant::now());
                                }
                            }
                            Some(RenameKeyOutcome::Cancel) => state.rename = None,
                            _ => {}
                        }
                    }
                    continue;
                }
                // ONE id-resolved dispatch (see [`session_picker_key`]): the
                // generic selection ids, then the `app.session.*` selector
                // ids, then the picker's own editing keys.
                match session_picker_key(kb, &key) {
                    SessionPickerKey::Up => {
                        state.selected = state.selected.saturating_sub(1);
                    }
                    SessionPickerKey::Down => {
                        state.selected = (state.selected + 1).min(display.len().saturating_sub(1));
                    }
                    SessionPickerKey::PageUp => {
                        state.selected = state.selected.saturating_sub(8);
                    }
                    SessionPickerKey::PageDown => {
                        state.selected = (state.selected + 8).min(display.len().saturating_sub(1));
                    }
                    SessionPickerKey::Confirm => {
                        clear();
                        return selected;
                    }
                    SessionPickerKey::Cancel => {
                        clear();
                        return None;
                    }
                    SessionPickerKey::Manage(action) => {
                        use crate::terminal::SessionsKeyAction as Action;
                        match action {
                            // Sort mode cycle (upstream
                            // `app.session.toggleSort`).
                            Action::ToggleSort => state.cycle_sort_mode(),
                            // Named-only filter (upstream
                            // `app.session.toggleNamedFilter`).
                            Action::ToggleNamedFilter => state.toggle_named_filter(),
                            // Path display toggle (upstream
                            // `app.session.togglePath`).
                            Action::TogglePath => state.toggle_path(),
                            // Rename (upstream `app.session.rename`).
                            Action::Rename => {
                                if let Some(path) = selected.clone() {
                                    let current = state
                                        .active_rows()
                                        .iter()
                                        .find(|row| row.path == path)
                                        .and_then(|row| row.name.clone())
                                        .unwrap_or_default();
                                    state.rename = Some(RenameState::new(path, &current));
                                }
                            }
                            // Delete (upstream `app.session.delete`).
                            Action::Delete => {
                                if let Some(path) = selected.clone() {
                                    let _ = state.start_delete_confirm(Some(path));
                                }
                            }
                            // Non-invasive delete alias (upstream
                            // `app.session.deleteNoninvasive`): only triggers
                            // with an empty query, otherwise forwarded to the
                            // input as a query edit.
                            Action::DeleteNoninvasive => {
                                if state.query.is_empty() {
                                    if let Some(path) = selected.clone() {
                                        let _ = state.start_delete_confirm(Some(path));
                                    }
                                } else {
                                    let previous = state.query.clone();
                                    state.query.pop();
                                    state.note_query_changed(&previous);
                                }
                            }
                        }
                    }
                    SessionPickerKey::Scope => {
                        state.toggle_list_all();
                    }
                    SessionPickerKey::Backspace => {
                        let previous = state.query.clone();
                        state.query.pop();
                        state.note_query_changed(&previous);
                    }
                    SessionPickerKey::Char(character) => {
                        let previous = state.query.clone();
                        state.query.push(character);
                        state.note_query_changed(&previous);
                    }
                    SessionPickerKey::Ignore => {}
                }
            }
            Ok(_) => {}
        }
    }
}

fn clear() {
    let mut stdout = std::io::stdout();
    let _ = crossterm::execute!(stdout, LeaveAlternateScreen);
}

/// Width used for rendering when the terminal size cannot be queried.
const FALLBACK_WIDTH: usize = 100;

/// Max visible rows (upstream `SessionList.maxVisible`).
const MAX_VISIBLE: usize = 10;

fn render(state: &PickerState, display: &[DisplayRow], width: usize, searching: bool) {
    let theme =
        |color: crate::ThemeColor, text: &str| crate::with_theme(|theme| theme.fg(color, text));
    let mut frame: Vec<String> = Vec::new();

    // Title + right side: scope/name/sort state (upstream
    // `SessionSelectorHeader.render`).
    let sort_label = state.sort_mode.label();
    let name_label = if state.named_only { "Named" } else { "All" };
    let scope_label = if state.list_all {
        "All dirs"
    } else {
        "Current dir"
    };
    let path_state = if state.show_path { "(on)" } else { "(off)" };
    frame.push(theme(crate::ThemeColor::Accent, "Resume a session"));
    frame.push(theme(
        crate::ThemeColor::Muted,
        &format!(
            "Sort: {sort_label} · Name: {name_label} · Scope: {scope_label} · path {path_state}"
        ),
    ));

    // Hint lines (upstream header hint block).
    match (&state.confirm_delete, &state.status, &state.rename) {
        (Some(_), _, _) => {
            frame.push(theme(
                crate::ThemeColor::Error,
                "Delete session? Enter confirm · Esc cancel",
            ));
        }
        (_, Some((message, is_error)), _) => {
            frame.push(theme(
                if *is_error {
                    crate::ThemeColor::Error
                } else {
                    crate::ThemeColor::Accent
                },
                message,
            ));
        }
        (_, _, Some(rename)) => {
            frame.push(theme(crate::ThemeColor::Accent, "Rename Session"));
            frame.push(crate::dialogs::render_input_line(rename.editor(), width));
            frame.push(theme(
                crate::ThemeColor::Muted,
                "Enter to save · Esc to cancel",
            ));
        }
        _ => {
            frame.push(theme(
                crate::ThemeColor::Muted,
                "Type to filter · re:<pattern> regex · \"phrase\" exact (upstream)",
            ));
            frame.push(theme(
                crate::ThemeColor::Muted,
                "ctrl+s sort · ctrl+n named · ctrl+d delete · ctrl+p path · ctrl+r rename · Tab all/dir · Enter resume · Esc cancel",
            ));
        }
    }
    frame.push(String::new());

    if display.is_empty() {
        let message = if searching {
            // The worker has not matched anything yet: an empty list here
            // means "still scanning", not "no sessions".
            "Searching sessions…"
        } else if state.named_only {
            "No named sessions found. Press ctrl+n to show all."
        } else {
            "No sessions found"
        };
        frame.push(theme(crate::ThemeColor::Muted, message));
    } else {
        let now = pir_core::ai::util::now_ms() as u128;
        let home =
            pir_core::session_manager::home_dir().map(|path| path.to_string_lossy().into_owned());
        let start = state
            .selected
            .saturating_sub(MAX_VISIBLE / 2)
            .min(display.len().saturating_sub(MAX_VISIBLE.min(display.len())));
        let end = (start + MAX_VISIBLE).min(display.len());
        for (index, entry) in display[start..end].iter().enumerate() {
            let index = start + index;
            let row = &state.active_rows()[entry.row];
            let is_selected = index == state.selected;
            let confirming = state
                .confirm_delete
                .as_ref()
                .is_some_and(|path| path == &row.path);
            let cursor = if is_selected { "› " } else { "  " };
            let prefix = entry.node.as_ref().map(tree_prefix).unwrap_or_default();
            let display_text = row
                .name
                .clone()
                .unwrap_or_else(|| row.first_message.clone());
            let mut right = format!(
                "{} {}",
                row.message_count,
                format_session_age(row.modified_ms, now)
            );
            if state.show_path {
                right = format!(
                    "{} {}",
                    shorten_path(&row.path.display().to_string(), home.as_deref()),
                    right
                );
            }
            let line = format!("{cursor}{prefix}{display_text}  {right}");
            let styled = if confirming {
                theme(crate::ThemeColor::Error, &line)
            } else if row.has_name() {
                theme(crate::ThemeColor::Warning, &line)
            } else {
                line
            };
            frame.push(truncate_to_width(&styled, width, "…"));
        }
        if start > 0 || end < display.len() {
            frame.push(theme(
                crate::ThemeColor::Muted,
                &format!("  ({}/{})", state.selected + 1, display.len()),
            ));
        }
        if searching {
            frame.push(theme(crate::ThemeColor::Muted, "  Searching…"));
        }
    }

    let mut stdout = std::io::stdout();
    let _ = crossterm::execute!(
        stdout,
        crossterm::cursor::MoveTo(0, 0),
        crossterm::terminal::Clear(crossterm::terminal::ClearType::All)
    );
    for line in &frame {
        let _ = writeln!(stdout, "{}", truncate_to_width(line, width, "…"));
    }
    let _ = stdout.flush();
}
