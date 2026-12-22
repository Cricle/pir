//! Alt-screen interaction family: transcript search, text selection,
//! copy-on-select flash, wheel-scroll routing and scrollbar decoration.
//!
//! Ports the upstream `packages/tui/src` pieces pir's renderer can support:
//! - `alt-screen-search.ts` — the search corpus/matching model (spans map
//!   corpus text back to `(row, startCol, endCol)` of the *rendered* frame
//!   lines), plus match-key retention across re-searches;
//! - `tui-alt-screen.ts` — viewport scrolling (`scrollBy` with follow-end
//!   semantics mirrored by [`TuiCore::set_scroll_offset`]), mouse selection
//!   with `fullscreenCopyOnSelect`, wheel routing (`ALT_WHEEL_SCROLL_MULTIPLIER`),
//!   the scrollbar geometry (`layout.ts getScrollbarGeometry`), the scrollbar
//!   click/drag scrubbing (`handleScrollbarMouseEvent` /
//!   `scrollScrollbarToPointer` / `getScrollbarTargetAt`) with the
//!   hover-active thumb (`updateScrollbarHover` / `setScrollbarHover` →
//!   `ScrollView.setScrollbarActive`), the jump-to-end indicator
//!   (`compositeScrollToEndIndicator` / `handleScrollToEndIndicatorMouseEvent`),
//!   the Windows right-click paste route (`handleRightClickPaste`), and the
//!   `flash()`/`AltScreenFlashContainer` transient messages;
//! - `wheel-scroll.ts` — via [`super::wheel_scroll`].
//! - `utils.ts::getOsc8LinkAtColumn` — the OSC 8 hyperlink covering a pointer
//!   column ([`osc8_link_at_column`]), captured on a left press and opened by
//!   the release that lands back on the same cell (`openUrl`), per
//!   `tui-alt-screen.ts::handleSelectionMouseEvent`; the side effect leaves as
//!   [`AltMouseRoute::OpenUrl`].
//!
//! The mouse router returns an [`AltMouseRoute`]: the event loop owns the
//! clipboard side of the right-click paste (`AltMouseRoute::PasteClipboard`
//! → inject the clipboard as one bracketed paste into the focused component)
//! and the browser side of a hyperlink click (`AltMouseRoute::OpenUrl(url)` →
//! launch the URL, upstream's `TuiAltScreenOptions.openUrl` callback).
//! [`handle_mouse_event`] stays as the bool ("repaint") wrapper for callers
//! and tests that do not need those routes.
//!
//! This module is deliberately pure: no terminal I/O. The caller (the
//! `terminal.rs` event loop) supplies crossterm events, the [`TuiCore`]
//! renderer handle and a clipboard callback.
//!
//! Documented deviations from upstream (see the parity notes in each item):
//! - key ids: the `tui.altScreen.*` family is not in pir's keybinding
//!   registry (`keybindings.rs` is frozen for the parity batch), so the
//!   upstream-verbatim DEFAULT keys below are used directly; user overrides
//!   for these ids are not honored yet.
//! - search matching is Unicode case-insensitive with the same per-code-point
//!   canonicalization as the upstream `giu` regex (ASCII fast path; `ß`/`SS`
//!   full foldings are not matched, exactly like `iu`); the query is a plain
//!   substring, not a pattern.
//! - selection columns are measured over grapheme clusters (upstream
//!   `sliceByColumn` / `applySearchTextHighlight`): copying and painting a
//!   range never split a ZWJ emoji, a flag pair or a wide CJK cell.
//! - double/triple click select word/line granularity and a drag then extends
//!   by the same unit (upstream `getClickCount` / `getWordSelection` /
//!   `getLineSelection`, 500 ms window). Crossterm events carry no click
//!   count, so the count is reconstructed here from successive left presses on
//!   the same word within [`DOUBLE_CLICK_INTERVAL`] — the same rule upstream
//!   applies to raw SGR presses.
//! - semantic prompt navigation (`previousPrompt`/`nextPrompt`) anchors on
//!   the user-message block's `userMessageBg` paint instead of the OSC 133
//!   `A` zone upstream's user-message component prepends — see
//!   [`prompt_start_rows`].
//! - the OSC 8 lookup reads the *undecorated* frame line mapped through
//!   [`TuiCore::screen_row_to_buffer_row`] (upstream reads
//!   `previousScreen[y]`, the decorated screen): pir's decorations only splice
//!   styling over the same cells (an OSC 8 run is copied verbatim), and this
//!   keeps the link lookup on the same screen→line mapping the selection
//!   coordinates use. The upstream `pressedUrl = range ? undefined :
//!   getOsc8LinkAtColumn(...)` guard applies directly: a double/triple click
//!   selects a word/line and never captures a link.
//! - the Rust renderers in this checkout emit the plain `text (url)` link
//!   fallback, not OSC 8 (`markdown.rs` / `ansi.rs` track SGR only), so
//!   [`AltMouseRoute::OpenUrl`] fires for whatever OSC 8 runs do reach a
//!   frame line — e.g. extension UI text whose JS side already carries the
//!   shim's own `getOsc8LinkAtColumn` port (`extensions/api/js/
//!   pi_tui_shim.js.txt` and its `hyperlink()`), or upstream-authentic frames
//!   once the markdown renderer emits them.
//! - transcript search is not confined to the materialized band: a query
//!   with no match in the band runs a bounded backward walk
//!   ([`SearchWalk`]) — the resident prefix the window does not materialize
//!   first, then older pages off disk — and materializes the page holding the
//!   newest match for the ordinary reveal. Matches outside the loaded pages
//!   are only found as the walk loads them, so `n/m` counts exactly what the
//!   walk brought in (see [`SearchWalk`] and [`SearchState::result_text`]).
//! - a query edit that leaves zero matches returns the viewport to its
//!   pre-search position ([`SearchState::begin`] captures it): a live-typed
//!   query can match on an early prefix (the play test's `z` in `zeta`) and
//!   jump, and the matchless continuation must not leave the view at that
//!   stale reveal. Upstream leaves it there.

use std::time::{Duration, Instant};

use crossterm::event::{KeyCode, KeyEvent, KeyModifiers, MouseButton, MouseEvent, MouseEventKind};
use unicode_segmentation::UnicodeSegmentation;
use unicode_width::UnicodeWidthChar;

use super::ansi;
use super::core::{PaintedLayout, TuiCore};
use super::theme::{with_theme, ThemeColor};
use super::wheel_scroll::{WheelScrollAccelerator, WheelScrollLines};

// Upstream `PAGE_SCROLL_OVERLAP` / `ALT_WHEEL_SCROLL_MULTIPLIER` /
// `DOUBLE_CLICK_INTERVAL_MS` / flash durations (`alt-screen-flash.ts`,
// `tui-alt-screen.ts`).

/// Rows of overlap when page-scrolling (upstream `PAGE_SCROLL_OVERLAP`).
pub const PAGE_SCROLL_OVERLAP: usize = 4;
/// Lines per Alt+wheel notch (upstream `ALT_WHEEL_SCROLL_MULTIPLIER`).
pub const ALT_WHEEL_SCROLL_MULTIPLIER: u32 = 5;
/// Default transient-message duration (upstream flash default).
pub const DEFAULT_FLASH_DURATION: Duration = Duration::from_millis(1000);
/// Duration of the "Copy failed" flash (upstream error-flash duration).
pub const COPY_ERROR_FLASH_DURATION: Duration = Duration::from_millis(5000);
/// How long the scrollbar stays visible after a scroll gesture.
pub const SCROLLBAR_LINGER: Duration = Duration::from_millis(1000);
/// Successive left presses on the same word within this window count as a
/// double/triple click (upstream `DOUBLE_CLICK_INTERVAL_MS = 500`,
/// tui-alt-screen.ts:81).
pub const DOUBLE_CLICK_INTERVAL: Duration = Duration::from_millis(500);
/// Word-selection joiners (upstream `TERMINAL_WORD_SELECTION_JOINERS`,
/// tui-alt-screen.ts:86): a run of letters/digits joins across one of these
/// single-character segments, so double-clicking `src/main.rs` selects the
/// whole path.
pub const WORD_SELECTION_JOINERS: [&str; 7] = ["/", "-", "+", "\\", "~", "_", "."];

// Upstream `tui.altScreen.*` default chords
// (packages/tui/src/keybindings.ts:160-209). pir's frozen registry does not
// carry this family yet.

/// Search-match highlight (upstream `searchMatchStyle` default: underline).
const MATCH_OPEN: &str = "\x1b[4m";
const MATCH_CLOSE: &str = "\x1b[24m";
/// Current search match (upstream `searchCurrentMatchStyle` default:
/// bold + reverse).
const CURRENT_MATCH_OPEN: &str = "\x1b[1;7m";
const CURRENT_MATCH_CLOSE: &str = "\x1b[22;27m";
/// Selection paint (reverse) and the scrollbar palette (upstream
/// `scroll-view.ts` defaults).
const SELECTION_OPEN: &str = "\x1b[7m";
const SELECTION_CLOSE: &str = "\x1b[27m";
/// Idle thumb (`┃`, upstream `scrollbarThumbStyle("┃")`).
const SCROLLBAR_THUMB: &str = "\x1b[37m\u{2503}\x1b[39m";
/// Hover-active thumb (`█`): upstream paints it while
/// `ScrollView.isScrollbarActive` holds, which only `setScrollbarActive` (the
/// pointer over the track) sets — see [`AltScreenState::set_scrollbar_hover`].
const SCROLLBAR_THUMB_ACTIVE: &str = "\x1b[37m\u{2588}\x1b[39m";
const SCROLLBAR_TRACK: &str = "\x1b[90m\u{2502}\x1b[39m";
/// The dim SGR pair upstream's `Input` uses for its placeholder and the search
/// component for its result count (`\x1b[2m … \x1b[22m`).
const DIM_OPEN: &str = "\x1b[2m";
const DIM_CLOSE: &str = "\x1b[22m";
/// Box-drawing characters of the search box (upstream
/// `AltScreenSearchComponent.render`).
const BOX_TOP_LEFT: char = '\u{250c}';
const BOX_TOP_RIGHT: char = '\u{2510}';
const BOX_BOTTOM_LEFT: char = '\u{2514}';
const BOX_BOTTOM_RIGHT: char = '\u{2518}';
const BOX_HORIZONTAL: char = '\u{2500}';
const BOX_VERTICAL: char = '\u{2502}';
/// The transcript search overlay's placement (upstream
/// `showOverlay(component, { anchor: "top-right", width: "40%", minWidth: 32,
/// margin: 1 })`) and the label margin it needs to paint its own borders.
const SEARCH_BOX_MARGIN: usize = 1;
const SEARCH_BOX_WIDTH_PERCENT: usize = 40;
const SEARCH_BOX_MIN_WIDTH: usize = 32;
const SEARCH_BOX_MIN_PAINT_WIDTH: usize = 8;
/// The prev/next affordances' arrow glyphs.
const SEARCH_PREVIOUS_ARROW: char = '\u{2191}';
const SEARCH_NEXT_ARROW: char = '\u{2193}';
/// The jump-to-end indicator's arrow (upstream `tui-renderer.ts`:
/// `" ↓ Jump to latest message · <shortcut> "`).
const SCROLL_TO_END_ARROW: char = '\u{2193}';
const SCROLL_TO_END_LABEL: &str = "Jump to latest message";

// ---------------------------------------------------------------------------
// Search corpus + matching (upstream `alt-screen-search.ts`)
// ---------------------------------------------------------------------------

/// One match segment: `row` is an absolute buffer row (a full-frame line
/// index), columns are visible-cell columns of that line.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SearchSegment {
    /// Absolute buffer row (a full-frame line index).
    pub row: usize,
    /// First painted visible-cell column of the segment.
    pub start_col: usize,
    /// One past the last painted visible-cell column.
    pub end_col: usize,
}

/// One search match, possibly spanning several rows (upstream
/// `AltScreenSearchMatch`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SearchMatch {
    /// One segment per covered row, in row order.
    pub segments: Vec<SearchSegment>,
}

/// Index match segments by absolute buffer row. The painter used to walk all
/// matches (up to `SEARCH_MATCH_LIMIT`) for EVERY painted row; with a 60-row
/// viewport and 5000 matches that is 300k segment visits per frame. One pass
/// here turns it into O(matches + rows) lookups. The bool marks the selected
/// match so the painter can pick the current-match ANSI pair.
#[doc(hidden)]
pub fn search_ranges_by_row(
    matches: &[SearchMatch],
    selected: Option<usize>,
) -> std::collections::BTreeMap<usize, Vec<(usize, usize, bool)>> {
    let mut by_row: std::collections::BTreeMap<usize, Vec<(usize, usize, bool)>> =
        std::collections::BTreeMap::new();
    for (match_index, matched) in matches.iter().enumerate() {
        let current = selected == Some(match_index);
        for segment in &matched.segments {
            by_row.entry(segment.row).or_default().push((
                segment.start_col,
                segment.end_col,
                current,
            ));
        }
    }
    by_row
}

#[derive(Debug)]
struct CorpusSpan {
    text_start: usize,
    text_end: usize,
    row: usize,
    start_col: usize,
    end_col: usize,
    linear_columns: bool,
}

#[derive(Debug, Default)]
pub(crate) struct SearchCorpus {
    text: String,
    /// `text` case-folded once at assembly time (upstream's `giu` regex
    /// canonicalizes both sides). ASCII text uses the cheap
    /// `to_ascii_lowercase` with identity offsets; non-ASCII text goes through
    /// the per-char Unicode canonicalization below.
    lower: String,
    /// `None` for ASCII-only corpora (folded byte offsets == original ones).
    /// `Some(offsets)` maps every folded byte to the byte offset of the
    /// ORIGINAL character that produced it, so a folded match translates back
    /// to the rendered line's columns even when a character's folded form has
    /// a different UTF-8 length (e.g. `ẞ` → `ß`).
    fold_offsets: Option<Vec<u32>>,
    spans: Vec<CorpusSpan>,
}

/// One non-space run of an ANSI-stripped frame line: the unit a
/// [`CorpusSpan`] indexes. Columns are visible cells (a tab counts three).
#[derive(Debug, Clone)]
struct CachedSearchRun {
    text: String,
    /// Folded byte length of `text` (PIR-TUI-011 incremental corpus: lets a
    /// splice compute the lowercased block length of reused rows without
    /// re-folding them).
    folded_len: usize,
    start_col: usize,
    width: usize,
    linear_columns: bool,
}

/// The parse of one frame line, tagged with the exact raw (still
/// ANSI-decorated) line so a refresh can reuse it while only the rows whose
/// content changed are stripped again. Keeping the raw line (instead of only
/// a fingerprint) makes the incremental corpus' common-prefix/suffix scan a
/// plain line compare, with no re-hash of the whole band on every band slide
/// (PIR-TUI-011).
#[derive(Debug, Clone)]
pub(crate) struct CachedSearchRow {
    raw: Box<str>,
    runs: Vec<CachedSearchRun>,
}

/// Frame-content-keyed corpus cache owned by [`SearchState`].
///
/// The caller hands [`refresh_search`] the whole frame on every rendered
/// frame and `TuiCore` bumps its frame version on every render, so a
/// version-keyed cache never hits. This cache keys on the CONTENT instead:
/// each row is fingerprinted, and only rows whose raw line changed are
/// ANSI-stripped and re-split. A refresh of unchanged content does no corpus
/// work at all — the assembled corpus, its lowercased haystack and the match
/// set are all reused. The cache is cleared when the search overlay closes;
/// a query edit keeps the row/corpus parse (query-independent) and only
/// re-runs the match set.
/// A single content index over the cached rows, shared by anchor discovery
/// and parse reuse within one incremental sync. Duplicates matter: an anchor
/// must be unique (ambiguous rows are marked `MAX`), while parse reuse still
/// accepts the FIRST duplicate (upstream's behavior).
pub(crate) struct RowContentIndex<'a> {
    first: std::collections::HashMap<&'a str, usize>,
    duplicate: std::collections::HashSet<&'a str>,
}

impl<'a> RowContentIndex<'a> {
    fn build(rows: &'a [CachedSearchRow]) -> Self {
        let mut first = std::collections::HashMap::with_capacity(rows.len());
        let mut duplicate = std::collections::HashSet::new();
        for (index, row) in rows.iter().enumerate() {
            if first.insert(row.raw.as_ref(), index).is_some() {
                duplicate.insert(row.raw.as_ref());
            }
        }
        Self { first, duplicate }
    }

    /// Unique old index for an anchor (reject duplicated content).
    fn unique(&self, raw: &str) -> Option<usize> {
        if self.duplicate.contains(raw) {
            return None;
        }
        self.first.get(raw).copied()
    }

    /// First old index for parse reuse (duplicates allowed).
    fn first(&self, raw: &str) -> Option<usize> {
        self.first.get(raw).copied()
    }
}

#[derive(Debug, Default)]
pub struct SearchFrameCache {
    /// Normalized query the cached corpus/matches belong to (empty = none).
    query: String,
    /// One entry per transcript row of the last prepared frame.
    rows: Vec<CachedSearchRow>,
    /// Assembled corpus (spans + lowercased haystack) for `rows`.
    corpus: SearchCorpus,
    corpus_valid: bool,
    matches_valid: bool,
    row_rebuilds: u64,
    corpus_builds: u64,
    match_runs: u64,
    /// Content-index builds since construction (PIR-BIN-169: the index must
    /// be built ONCE per sync, not once per parse call + once for the anchor).
    content_index_builds: std::cell::Cell<u64>,
    /// Anchor candidates actually extended (dedup + pruning).
    anchor_candidates_tried: std::cell::Cell<u64>,
    /// Per-row `unchanged` comparisons during anchor extension.
    anchor_compares: std::cell::Cell<u64>,
}

/// Find the longest contiguous block of old rows that reappears anywhere
/// in the new frame. A windowed band slide keeps the band rows verbatim,
/// but the bottom status/search rows change on every keystroke or
/// wall-clock tick, so the aligned prefix/suffix scans can both collapse
/// even though almost the whole old band is still present at a shifted
/// position. Sampling a few unique anchors (tail first, then spread
/// through the frame) and extending them both ways recovers that block
/// for reuse (PIR-TUI-011).
///
/// Diagnostic work counters for anchor discovery (Cell so the free function
/// can record work through a shared reference).
pub(crate) struct AnchorCounters {
    candidates: std::cell::Cell<u64>,
    compares: std::cell::Cell<u64>,
}

/// Which rows of a frame may have changed since the last [`SearchFrameCache`]
/// prepare (see [`SearchFrameCache::prepare_with_hint`]).
#[derive(Debug, Clone, Copy)]
enum RowChange {
    /// No hint: re-fingerprint every row.
    Unknown,
    /// The caller proved no row changed (row counts still checked).
    None,
    /// Only this inclusive range may have changed.
    Range(usize, usize),
}

/// Hard cap on one query's match collection. A one-character query over a
/// large band could otherwise allocate a `SearchMatch` (with its segment
/// vector) per character; 5k matches is far beyond what the `n/m` UI or a
/// user can navigate, and keeps the per-query allocation bounded without a
/// second pass to count the rest.
pub const SEARCH_MATCH_LIMIT: usize = 5000;

/// Frame-decoration context computed by the renderer (see
/// [`TuiCore::set_decorator`]).
#[derive(Debug, Clone, Copy, Default)]
pub struct FrameDecorateContext {
    /// Terminal width in columns.
    pub width: usize,
    /// `true` when painting a scrolled window (transcript slice + dock)
    /// instead of the full frame.
    pub windowed: bool,
    /// Absolute buffer row painted at the top of the transcript area
    /// (0 when windowed; `previous_viewport_top` otherwise).
    pub window_start: usize,
    /// Index within the painted lines where the dock begins
    /// (`lines.len()` when the dock is absent).
    pub dock_start: usize,
    /// Index within the painted lines of the first visible row
    /// (0 when windowed; the viewport top otherwise).
    pub visible_top: usize,
    /// Absolute buffer row one past the last transcript row
    /// (`frame_len - dock_height`).
    pub transcript_end: usize,
    /// Current scrollback offset in rows (0 = follow the end).
    pub scroll_offset: usize,
}

/// Scrollbar visibility (upstream `fullscreenScrollbar`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ScrollbarMode {
    Auto,
    Always,
    Hidden,
}

/// Resolved alt-screen interaction settings (upstream `TuiAltScreenOptions`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AltScreenConfig {
    /// Scrollbar visibility (upstream `fullscreenScrollbar`).
    pub scrollbar: ScrollbarMode,
    /// Copy the selection to the clipboard on mouse-up (upstream
    /// `fullscreenCopyOnSelect`).
    pub copy_on_select: bool,
}

/// Live cell for the resolved `fullscreen*` settings.
///
/// The TUI installs one at startup and reads it per frame / per event instead
/// of capturing the startup snapshot: `/settings` can change
/// `fullscreenScrollbar` (= `ScrollbarMode`) and `fullscreenCopyOnSelect`
/// after a runtime `switchTuiMode`, and the very next frame must honor the
/// new values (upstream `settingsManager.getFullscreen*()` getters).
#[derive(Debug)]
pub struct LiveAltScreenConfig {
    config: std::sync::Mutex<AltScreenConfig>,
}

/// Transcript search state (upstream `ActiveSearch`, input-model reduced to
/// append/backspace — upstream hosts a full editor in the search overlay).
#[derive(Debug, Default)]
pub struct SearchState {
    /// Whether the search box is open.
    pub active: bool,
    /// The raw query as typed.
    pub query: String,
    /// Matches against the last-refreshed frame.
    pub matches: Vec<SearchMatch>,
    /// The current match index; `None` = nothing selected yet.
    pub selected: Option<usize>,
    /// The frame version the last refresh was accepted for. This is only the
    /// caller's change signal; the corpus/matches themselves are keyed by
    /// frame CONTENT (see [`SearchFrameCache`]) — `TuiCore` advances the
    /// version on every render, unchanged or not.
    pub frame_version: u64,
    /// Content-keyed corpus/match cache. Survives frames (only changed rows
    /// are re-stripped) and query edits (rows/corpus are query-independent;
    /// only the match set is recomputed); cleared when the overlay closes.
    pub cache: SearchFrameCache,
    /// The navigation button the pointer is over (upstream
    /// `AltScreenSearchComponent.hoveredNavigationDirection`): drives the
    /// underline of `searchNavigationButtonStyle(text, hovered)`.
    pub hovered_nav: Option<SearchNav>,
    /// The live backward paging walk of the query (windowed huge sessions;
    /// see [`SearchWalk`]). Windowed mode only: a regular session's whole
    /// transcript is materialized, so there is nothing to walk.
    pub walk: SearchWalk,
    /// Viewport offset from before the box opened (`None` = the box was not
    /// opened through [`route_alt_screen_key`], e.g. a test seeding `active`).
    /// A query edit that leaves zero matches returns the view here instead of
    /// leaving it at a position a previous prefix's reveal scrolled it to.
    pub origin_offset: Option<usize>,
    /// Whether the pre-search view was held at the end without following
    /// ([`TuiCore::follow_suppressed`]); restored together with
    /// [`SearchState::origin_offset`].
    pub origin_pinned: bool,
    /// Whether the live search has moved the viewport (a reveal). Only then
    /// may a zero-match edit restore the pre-search viewport — a query typed
    /// entirely without matches never moves it in the first place.
    pub revealed: bool,
}

/// Search navigation direction (upstream `AltScreenSearchComponent.
/// getNavigationDirectionAt`'s `-1 | 1`): the previous/next match affordance.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SearchNav {
    /// `↑ <tui.altScreen.searchPrevious>` — the previous match.
    Previous,
    /// `↓ <tui.altScreen.searchNext>` — the next match.
    Next,
}

/// Page bound of ONE backward search walk: how many older pages (resident
/// probe slices + disk pages) a single query may walk before the walk stops
/// at its bound — the empty state then stays partial
/// ([`SearchWalkOutcome::Capped`]).
///
/// The search box is live-typed, so the walk must be bounded: sixteen page
/// reads per query, with the byte bound below stopping a session of many tiny
/// pages earlier (the load-more page the loop reads is itself capped at 1 MiB,
/// so a huge session usually spends the byte budget first). A walk stopped
/// here reports a partial state — never the whole-session "No matches"
/// (see [`SearchWalkOutcome::Capped`]).
pub const SEARCH_WALK_MAX_PAGES: usize = 16;

/// Byte bound of ONE backward search walk, in payload bytes — the same
/// measure the transcript window budgets in (`entry_payload_bytes`). The walk
/// materializes the page it finds, so its bound is kept at the order of the
/// window's own byte budget: a query never grows the materialized band past
/// what scrolling the same distance would. Only DISK pages count here:
/// resident-prefix probes are bounded by [`SEARCH_WALK_MAX_PAGES`] alone and
/// must not let an earlier query's loaded prefix starve this query's read
/// budget.
pub const SEARCH_WALK_MAX_BYTES: usize = 4 * 1024 * 1024;

/// Why a backward search walk stopped (`None` = it has not).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SearchWalkOutcome {
    /// The walk reached the start of the session (or the session offers no
    /// older pages at all): the whole history was searched, so the upstream
    /// "No matches" is the honest empty state.
    Exhausted,
    /// The walk materialized a page holding a match and the band search
    /// confirmed it (`finish`), or the materialized band holds matches
    /// regardless of the walk (`settle`). The box shows `n/m` while those
    /// matches stay materialized; if scrolling unmaterializes them the box
    /// falls back to the loaded-content empty state, exactly like upstream
    /// searching its scroll content.
    Found,
    /// The walk stopped at its bound ([`SEARCH_WALK_MAX_PAGES`] /
    /// [`SEARCH_WALK_MAX_BYTES`]) or a page read failed: older history was
    /// NOT searched, and the box must not claim it was.
    Capped,
}

/// What the loop must do next to advance the live search's backward walk.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SearchWalkPlan {
    /// Nothing to do.
    Idle,
    /// Probe the resident prefix the window does not materialize (the loop
    /// takes a page-sized slice immediately above the band top and answers
    /// through [`SearchWalk::note_probe`]). Those entries are already in
    /// memory: re-reading them from disk is impossible (the disk cursor sits
    /// BELOW them), so a match there would otherwise be unfindable.
    ProbeResident,
    /// Read the next older page at `cursor` (`WorkerCommand::LoadOlder`); the
    /// walk has already been tagged for the reply ([`SearchWalk::take_reply`]).
    ReadPage { cursor: u64 },
}

/// The live backward paging walk of an open search box (windowed sessions): a
/// query with no match in the materialized band probes the resident prefix the
/// window does not materialize, then pulls older pages off disk
/// (`WorkerCommand::LoadOlder`) until it finds the newest page holding a
/// match, reaches the session start, or hits its bound.
///
/// Nothing new is materialized while the walk searches — the pages are probed
/// in a scratch render (the loop's `probe_older_page`) — so a walk over a
/// huge session costs one render of each page it reads, not a growing band.
/// The page holding the match is then materialized in the band (the window's
/// top held, see [`search_holds_band`]) and the ordinary band search the
/// caller runs after the next render is the authority: it fills
/// `SearchState::matches` and the reveal scrolls to it, so `n/m` counts
/// exactly the matches of the content the walk loaded.
///
/// Reads are serialized with the transcript's own scroll-up load-more (the
/// loop shares one in-flight flag), so at most one page is ever on the wire
/// and [`SearchWalk::take_reply`] can attribute a reply to (only) this walk.
/// Every query edit re-arms the walk ([`SearchState::walk`] is bumped by
/// `start`), which is also the cancellation: a reply from the superseded walk
/// lands as a plain load-more chunk and can never complete the new walk.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct SearchWalk {
    /// Query the walk belongs to; empty = no walk.
    query: String,
    /// Bumped by every arm/cancel: a reply that lands after the bump belongs
    /// to an older walk (or to the scroll-up path) and is not this walk's page.
    generation: u64,
    /// The generation of the page read currently on the wire (`None` = none).
    in_flight: Option<u64>,
    /// Entries above the band top this walk has already probed, as a DISTANCE
    /// (a prepend shifts the band top and stays valid; a page the walk did not
    /// probe — the scroll-up path's, or a release that grew the region at its
    /// bottom — resets it, see [`SearchWalk::reset_probe`]).
    probed_entries: usize,
    /// Pages probed/read by this walk (resident slices count as pages).
    pages: usize,
    /// Payload bytes read from disk by this walk. Resident probes do not
    /// count (they materialize nothing; see [`SearchWalk::note_probe`]).
    bytes: usize,
    /// A found page is materialized and waits for the band check
    /// (`finish_search_walk_check`).
    completing: bool,
    /// How the walk stopped (`None` = still walking or never armed).
    outcome: Option<SearchWalkOutcome>,
    /// The walk materialized a page into the band: its top must be held while
    /// the reveal is on screen ([`SearchWalk::holds_band`]).
    revealed: bool,
}

/// The search box's painted layout (upstream `AltScreenSearchComponent.render`
/// plus its overlay's `top-right`, `40%`/min-32, margin-1 placement): the box's
/// screen rect, the bottom rule's rule widths, and the navigation buttons'
/// hit rects — all in screen coordinates, so the decorator and the mouse router
/// agree cell for cell.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SearchBoxLayout {
    /// Screen row of the box's top rule.
    pub top: usize,
    /// Screen column of the box's left border.
    pub left: usize,
    /// Outer box width (borders included).
    pub width: usize,
    /// Inner width (`width - 2`).
    pub inner: usize,
    /// The previous-match button's label (upstream falls back to the bare
    /// arrow, then hides the buttons, as the box narrows).
    pub previous_label: Option<String>,
    /// The next-match button's label; `None` = no buttons painted.
    pub next_label: Option<String>,
    /// The separator between the two buttons.
    pub separator: String,
    /// Horizontal rule cells left of the buttons on the bottom rule.
    pub left_rule: usize,
    /// Horizontal rule cells right of the buttons.
    pub right_rule: usize,
    /// The previous button's screen columns `[start, end)`; `(0, 0)` when the
    /// buttons are hidden.
    pub previous: (usize, usize),
    /// The next button's screen columns `[start, end)`.
    pub next: (usize, usize),
}

/// An ordered selection span in absolute buffer coordinates
/// `(row, visible_col)`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SelectionSpan {
    pub start: (usize, usize),
    pub end: (usize, usize),
}

/// Shared alt-screen interaction state (search + selection + flash), owned by
/// the event loop and read by the frame decorator.
#[derive(Debug, Default)]
pub struct AltScreenState {
    pub search: SearchState,
    pub selection: Option<SelectionSpan>,
    /// In-progress mouse selection anchor (absolute buffer coordinates).
    selection_anchor: Option<(usize, usize)>,
    /// In-progress mouse selection focus (absolute buffer coordinates); the
    /// painted [`AltScreenState::selection`] is the ordered anchor/focus span.
    selection_focus: Option<(usize, usize)>,
    /// A drag actually moved: a plain click clears the selection instead of
    /// copying (upstream `selectionDragged`).
    selection_dragged: bool,
    /// The unit a double/triple click selected; a drag extends by the same
    /// unit (upstream `selectionGranularity`).
    selection_granularity: SelectionGranularity,
    /// The word/line range the click selected, kept across a drag so the
    /// extension stays word/line-aligned (upstream `selectionInitialRange`).
    selection_initial_range: Option<SelectionSpan>,
    /// Last word click, for double/triple-click detection (upstream
    /// `lastClick`). Cleared by a drag and by a scrollbar grab.
    last_click: Option<LastClick>,
    /// Upstream `TuiAltScreen.pressedUrl`: the OSC 8 hyperlink under the
    /// press point ([`osc8_link_at_column`] over the frame line the pointer's
    /// screen row shows), remembered until the release decides — a click that
    /// lands on the same cell opens it ([`AltMouseRoute::OpenUrl`]), a drag
    /// drops it.
    pressed_url: Option<String>,
    pub flash: Option<(String, Instant, Duration)>,
    scrollbar_linger: Option<Instant>,
    /// Upstream `TuiAltScreen.scrollbarHover`: the pointer is over the
    /// transcript's track (`ScrollView.isScrollbarActive`).
    scrollbar_hover: bool,
    /// Upstream `TuiAltScreen.scrollbarDrag`: the grab offset in rows while a
    /// scrollbar drag is live (one scrollable, so no view reference is kept).
    scrollbar_drag: Option<usize>,
    /// Upstream `hasOverlay()`: `true` while a dialog/selector owns the focus.
    /// The event loop sets it (the mouse gate already blocks non-wheel events
    /// while an overlay is open); it additionally clears the scrollbar hover
    /// and refuses a bar grab so a gesture can never straddle an overlay.
    overlay_focus: bool,
    /// Upstream `TuiAltScreen.scrollToEndIndicatorRect`: the painted
    /// jump-to-end label, kept for observability — the mouse router
    /// recomputes it from the painted layout, so a frame that predates a
    /// resize can never wedge a stale rect.
    scroll_to_end_rect: Option<TextRect>,
    /// Mirror of `TuiCore::follow_suppressed` for the frame decorator, which
    /// only sees the painted frame: the follow path hands it
    /// `scroll_offset: 0` whether or not the view is following, so the
    /// search-reveal pin (`scrollTo(disableFollow)`) would otherwise keep the
    /// jump-to-end indicator hidden. Refreshed by every routed key/mouse event
    /// and by [`scroll_to_match`]; the router itself reads the core directly.
    follow_pinned_at_end: bool,
    /// The terminal height the interaction layer last saw: set by every routed
    /// key/mouse event (`TuiCore::rows`) and by every painted frame (the
    /// windowed frame IS the screen; a follow frame with a positive
    /// `visible_top` spans `frame_len - visible_top` screen rows). The follow
    /// decorator needs it to resolve the screen top after
    /// `TuiCore::invalidate_frame` zeroes the ctx's `visible_top` for one full
    /// repaint — see [`follow_screen_top`] (the function's docs carry the why).
    /// `0` = not known yet (the session's first frame).
    screen_rows: usize,
    /// W11-C: the live keybinding map the viewport router resolves its ids
    /// against. The loop installs it once per session (`set_keybindings`), so
    /// a settings override for `tui.altScreen.*` reaches the router; `None`
    /// (tests, a host without settings) keeps the upstream-verbatim defaults
    /// in [`ALT_SCREEN_KEYBINDINGS`].
    keybindings: Option<crate::keybindings::Keybindings>,
    /// W11-C: the half-page scroll delta, set by the latest routed key/mouse
    /// event (the router is the only writer). `None` = the generic formula
    /// (viewport / 2) applies. Pure seam for tests that cannot stand up a
    /// rendered frame.
    half_page_step: Option<usize>,
    /// W11-C: lines moved by the last viewport scroll ([`AltScreenState::scroll_step`]),
    /// so a test can pin the exact delta each `tui.altScreen.*` action used.
    last_scroll_step: Option<isize>,
}

/// Transcript viewport geometry for one frame (upstream `ScrollView`'s
/// `contentHeight`/`viewportHeight` pair plus the largest in-bounds
/// `scrollTop`): the row one past the last transcript row, the transcript
/// viewport height, and `max_offset = contentHeight - viewportHeight`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ViewportGeometry {
    /// Row one past the last transcript row (the dock starts here).
    pub transcript_end: usize,
    /// Transcript viewport height in rows.
    pub viewport_height: usize,
    /// Largest in-bounds scroll offset (`contentHeight - viewportHeight`).
    pub max_offset: usize,
}

/// The transcript clip as the mouse family sees it, in SCREEN coordinates: the
/// clip starts at screen row 0 (the transcript is the alt-screen layout's top
/// region), `scroll_top` is the absolute buffer row painted at its top and
/// `content_height` the absolute row one past the last transcript row.
///
/// This is upstream `getScrollViewBox(layout, scrollView)` reduced to the one
/// scrollable pir paints (`clip.height` + `ScrollView.scrollTop` /
/// `contentHeight`), which is all [`scrollbar_geometry`] and
/// [`scroll_to_end_indicator_rect`] need.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct ClipGeometry {
    /// Rows of the transcript clip currently on screen.
    pub clip_height: usize,
    /// Absolute buffer row one past the last transcript row.
    pub content_height: usize,
    /// Absolute buffer row painted at the clip's top (upstream `scrollTop`).
    pub scroll_top: usize,
}

/// Scrollbar hit geometry (upstream `layout.ts ScrollbarGeometry`) in SCREEN
/// coordinates: `track_top` is the clip's first screen row, `thumb_top` the
/// thumb's first row **relative to the track** (the track always starts at
/// `track_top`, so the two coincide only at offset 0).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ScrollbarGeometry {
    /// The bar's column (the terminal's last column).
    pub column: usize,
    /// First screen row of the track.
    pub track_top: usize,
    /// Track height in rows (the transcript clip's height).
    pub track_height: usize,
    /// First row of the thumb, relative to `track_top`.
    pub thumb_top: usize,
    /// Thumb height in rows.
    pub thumb_height: usize,
    /// Upstream `maxScrollTop` (`contentHeight - viewportHeight`).
    pub max_scroll_top: usize,
    /// `ScrollView.isScrollbarVisible` for this frame. Both the press and the
    /// hover hit-tests pass `includeHiddenAuto` (pir's press-hit deviation:
    /// a press on a faded `"auto"` bar's track proves the pointer is there
    /// and must grab it), so this flag is the painted/visible state, not a
    /// press precondition.
    pub visible: bool,
}

/// One painted text rectangle in screen coordinates (upstream
/// `ScrollToEndIndicatorRect`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TextRect {
    /// Screen row of the painted text.
    pub row: usize,
    /// First screen column of the painted text.
    pub column: usize,
    /// Visible width of the painted text.
    pub width: usize,
}

/// The `tui.altScreen.*` default chords, upstream-verbatim from
/// `packages/tui/src/keybindings.ts` (`TUI_KEYBINDINGS`, the "intentionally
/// shadow the unmodified editor bindings in fullscreen mode" block).
///
/// pir's frozen registries deliberately do NOT carry this family:
/// `tui/keybindings.rs::TUI_KEYBINDING_DEFINITIONS`'s doc says the whole
/// `tui.altScreen.*` viewport family "is an app-layer concern in pir"
/// (routed from this module), and `config/keybindings.rs::
/// default_keybinding_definitions_for` carries only the three ids the
/// coding-agent layer rebinds (`search`, `previousPrompt`, `nextPrompt`, with
/// their Windows variants). The upstream-verbatim defaults for the rest
/// therefore live HERE, next to the router that implements them, so the
/// routing predicates and the labels (`keyDisplayText` for the jump-to-end
/// indicator, the search component's `formatKey` for its buttons) read one
/// table. Settings overrides still resolve through the config layer first (see
/// [`key_display_text`]); an override for an id this table owns is not honored
/// yet, matching the module header's keybinding note.
const ALT_SCREEN_KEYBINDINGS: &[(&str, &[&str])] = &[
    // W11-C: the six viewport ids that complete the upstream family. Upstream
    // ships line/half-page unbound by default (user-bindable only) and
    // pageUp/pageDown on the plain keys.
    ("tui.altScreen.pageUp", &["pageUp"]),
    ("tui.altScreen.pageDown", &["pageDown"]),
    ("tui.altScreen.halfPageUp", &[]),
    ("tui.altScreen.halfPageDown", &[]),
    ("tui.altScreen.lineUp", &[]),
    ("tui.altScreen.lineDown", &[]),
    (
        "tui.altScreen.previousPrompt",
        &["ctrl+shift+up", "ctrl+up"],
    ),
    (
        "tui.altScreen.nextPrompt",
        &["ctrl+shift+down", "ctrl+down"],
    ),
    ("tui.altScreen.search", &["ctrl+shift+f"]),
    ("tui.altScreen.searchNext", &["enter", "ctrl+g"]),
    (
        "tui.altScreen.searchPrevious",
        &["shift+enter", "ctrl+shift+g"],
    ),
    ("tui.altScreen.searchClose", &["escape"]),
    ("tui.altScreen.top", &["ctrl+home"]),
    ("tui.altScreen.bottom", &["ctrl+end"]),
];

/// Overscroll policy of one scrollable in the wheel chain (upstream
/// `ScrollViewOptions.overscroll`, default `"chain"`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Overscroll {
    /// A leftover delta keeps travelling outward (upstream default).
    #[default]
    Chain,
    /// The chain stops here: the leftover does not reach the enclosing scroll
    /// views (upstream `"contain"`; the primary-transcript fallback below is a
    /// separate rule and still applies).
    Contain,
}

/// One scrollable as upstream `ScrollView` models it, for the wheel chain and
/// the viewport state machine: top-anchored `scrollTop` over
/// `contentHeight - viewportHeight`, the `follow: "end"` flags, and the
/// overscroll policy. (pir's viewport stores the inverted offset-from-end and
/// converts at the boundary — see [`scroll_view_scroll_by`].)
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct WheelScrollView {
    /// Overscroll policy.
    pub overscroll: Overscroll,
    /// Whether the pointer is inside this view's rect (upstream
    /// `getScrollViewsAt`'s containment test). A view the pointer missed is
    /// skipped by the chain but still participates in the primary fallback.
    pub hit: bool,
    /// Upstream `ScrollView.scrollTop`.
    pub scroll_top: usize,
    /// Upstream `maxScrollTop = max(0, contentHeight - viewportHeight)`.
    pub max_scroll_top: usize,
    /// Upstream `ScrollViewOptions.follow === "end"` (the fullscreen
    /// transcript, `chat-viewport.ts:24`).
    pub follow_end: bool,
    /// Upstream `ScrollView.followingEnd`: the view tracks the content end.
    pub following: bool,
    /// Upstream `ScrollView.followSuppressedAtEnd`: at the end but held there
    /// (`scrollTo(end, { disableFollow: true })`).
    pub follow_suppressed_at_end: bool,
}

/// The marker upstream scans for: a line opening with the OSC 133 prompt-start
/// zone (`OSC133_PROMPT_START = /^\x1b\]133;A(?:\x07|\x1b\\)/`).
const OSC133_PROMPT_START: &str = "\x1b]133;A";

/// Selection unit of the live mouse gesture (upstream
/// `selectionGranularity`).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum SelectionGranularity {
    #[default]
    Character,
    Word,
    Line,
}

/// One successful click, kept for double/triple-click detection (upstream
/// `lastClick`).
#[derive(Debug, Clone, Copy)]
struct LastClick {
    at: Instant,
    /// 1, 2 or 3 (a fourth click cycles back to 1).
    count: u8,
    row: usize,
    /// The clicked word's column range; only same-word clicks chain.
    start_col: usize,
    end_col: usize,
}

/// What the event loop should do with a key the alt-screen family wants.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AltKeyRoute {
    /// The family consumed the key (do not dispatch to the editor).
    Consumed,
    /// No alt-screen behavior for this key; dispatch normally.
    Passthrough,
    /// `app.suspend` was routed (the caller resolves the chord through the
    /// keybinding table; default ctrl+z outside native win32, EMPTY there).
    Suspend,
    /// `app.thinking.toggle` was routed (default ctrl+t; same table-driven
    /// caller dispatch).
    ToggleThinking,
}

/// The search box's navigation ids with their `navigate_search` direction,
/// in upstream's check order (`tui-alt-screen.ts:735-742`: next before
/// previous). Kept as one table so [`route_alt_screen_key`]'s exact-SHIFT and
/// lenient passes cannot drift apart.
const SEARCH_NAV_IDS: &[(&str, i32)] = &[
    ("tui.altScreen.searchNext", 1),
    ("tui.altScreen.searchPrevious", -1),
];

/// What the event loop should do with one mouse event (the side the router
/// cannot perform itself, mirroring [`AltKeyRoute`] for keys).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AltMouseRoute {
    /// Nothing changed: no repaint, nothing for the caller to do.
    Ignore,
    /// The alt-screen interaction layer changed the frame: repaint.
    Repaint,
    /// Upstream `handleRightClickPaste`'s `onRightClickPaste`: the caller
    /// reads the clipboard and injects it into the focused component as ONE
    /// bracketed paste (the gate's paste path, see the function docs).
    PasteClipboard,
    /// Upstream `TuiAltScreenOptions.openUrl`: the caller opens `url` in the
    /// browser. Returned by `handleSelectionMouseEvent`'s release branch when
    /// a left click lands on the same cell as its press and that cell carried
    /// an OSC 8 hyperlink — the click is consumed (no selection is kept, no
    /// copy-on-select runs) exactly like upstream's early `return`.
    OpenUrl(String),
}

// Sub-module surfaces: the items below the facade keep their historical
// `pir_tui::altscreen_search::…` paths through these glob re-exports.
mod decorate;
pub use decorate::*;
mod key_route;
pub use key_route::*;
mod line_columns;
pub use line_columns::*;
mod osc8;
pub use osc8::*;
mod prompt_rows;
pub use prompt_rows::*;
mod scroll_keys;
pub use scroll_keys::*;
mod scroll_ops;
#[allow(unused_imports)] // impl-only module: the facade declares the types
pub(crate) use scroll_ops::*;
mod scrollbar_geom;
pub use scrollbar_geom::*;
mod search_box;
pub use search_box::*;
mod search_cache;
pub use search_cache::*;
mod search_corpus;
pub use search_corpus::*;
mod search_query;
pub use search_query::*;
mod search_state;
mod search_walk;
pub use search_walk::*;
mod selection;
pub use selection::*;
mod selection_helpers;
pub use selection_helpers::*;
mod wheel;
pub use wheel::*;
