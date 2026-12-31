//! Core TUI: components + differential main-screen renderer.
//!
//! Port of `pi-tui`'s rendering model: components produce ANSI line
//! buffers; [`TuiCore`] compares them against the previous frame and
//! repaints only the changed rows (synchronized output brackets each
//! update). First render streams everything without clearing; width or
//! height changes trigger a full repaint; appended lines write
//! incrementally — exactly the upstream `TuiMainScreen.doRender` rules.

// Pre-existing baseline lints (tui is frozen for the parity batch).
#![allow(clippy::type_complexity)]
#![allow(clippy::unnecessary_min_or_max)]
#![allow(clippy::needless_range_loop)]
#![allow(clippy::repeat_once)]

use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

use super::ansi;
use super::program_status::{
    format_program_status, is_program_status_reply, ProgramStatus, ProgramStatusNegotiation,
    ProgramStatusReporter, ProgramStatusState,
};

// ---------------------------------------------------------------------------
// Frame-work counters (a measurement seam, `parser.copy_count()` precedent)
// ---------------------------------------------------------------------------

/// How much work one frame's per-row passes did, counted at the follow-end
/// render path:
///
/// - `rebuilt_rows` / `rerendered_rows`: rows the content components actually
///   re-rendered in [`TuiCore::frame_lines`] (`render_into` /
///   [`Component::render_block_into`] ran). A frame whose component content
///   revisions are unchanged reports 0 here and serves the whole transcript
///   band from the per-component caches (`cached_rows`) instead of rebuilding
///   it. A component that implements [`Component::content_blocks`] reports
///   only the CHANGED blocks' rows here: a streaming delta or one settled tool
///   block re-renders that entry's block, not the materialized band;
/// - `rebuilt_blocks`: cache-miss blocks that actually re-ran
///   `render_block_into` (one per whole-component miss for components without
///   a block decomposition). `rebuilt_blocks == 0` on a steady frame;
/// - `cached_rows`: rows served without re-running their component or block.
///   A cache hit at an unchanged frame position whose raw canvas is still
///   clean is served without any per-row comparison; when the canvas was
///   decorated/clamped or the block moved, the hit still compares each row
///   with the canvas and only writes rows whose bytes differ (see
///   `cache_copy_bytes`);
/// - `cache_copy_bytes`: bytes actually written from a component/block cache
///   into the frame canvas. A steady hit writes zero bytes; a content change
///   writes only the rows that differ (instead of the whole band the pre-fix
///   path copied);
/// - `cache_buffer_allocs` / `cache_buffer_reuses`: cache-miss render targets.
///   A miss renders into the slot's existing row buffer when there is one
///   (`reuses`); only the first render of a component/block allocates a fresh
///   `Vec<String>` (`allocs`). The pre-fix miss allocated a new `Vec` on every
///   content frame and then copied its rows into the frame canvas;
/// - `snapshot_rows` / `snapshot_bytes`: rows/bytes actually copied when the
///   fresh raw frame hands its row buffers over to the alt-screen search
///   snapshot. The displaced snapshot buffer becomes the frame's work buffer
///   and already holds the previous raw rows, so only rows whose content
///   changed are copied — a steady frame copies zero rows and bytes;
/// - `diff_scanned_rows`: rows the changed-line scan compared against the
///   previous frame. The regular main screen uses the frame builder's exact
///   dirty-row markers (from the same byte comparisons that fill the canvas)
///   and scans only rows whose raw bytes changed; without trustworthy markers
///   (a decorated/clamped prior canvas, or a length change) it falls back to
///   the full `max(new, previous)` scan. The windowed path diffs only the
///   painted viewport;
/// - `diff_skipped_rows`: rows the regular path proved unchanged from the
///   dirty-row markers and therefore did not compare. `diff_scanned_rows +
///   diff_skipped_rows` equals the `max(new, previous)` frame height whenever
///   the marker fast path ran;
/// - `reset_rows`: rows [`TuiCore`] appended the segment reset to — i.e. the
///   rows the frame actually WROTE (the reset is lazy: an unwritten row keeps
///   the baseline bytes it was written with, reset included).
///
/// The builders still touch O(frame height) rows on an unversioned component,
/// but the transcript cache serves unchanged blocks without comparing them,
/// and the snapshot copy / changed-line scan visit the exact dirty rows only.
/// The counters exist so tests can pin that work without timing — allocation
/// counts cannot see a `clone_from`/compare/`push_str` pass.
///
/// Cost: one `Relaxed` `fetch_add` per pass per frame (the per-row values are
/// accumulated in a local and published once), no allocation, no lock. In
/// release this is a handful of instructions on a path that already touches
/// every row; [`FrameWork::snapshot`] is the only reader.
#[doc(hidden)]
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct FrameWork {
    pub rebuilt_rows: u64,
    /// Cache-miss blocks that actually re-ran a block render this frame.
    /// One per whole-component miss for components without a block
    /// decomposition; zero on a steady frame.
    pub rebuilt_blocks: u64,
    /// Rows produced by components/blocks that actually re-ran `render_into`
    /// / `render_block_into` this frame. A frame whose content revisions are
    /// unchanged serves every transcript row from the row caches and reports
    /// zero here (the dock's rows are the only remaining work). For a block
    /// whose append-stable prefix was carried in its own row pool (a live
    /// streaming Markdown block), this counts only the rows past that carried
    /// prefix — the prefix rows are reported through `cached_rows`.
    pub rerendered_rows: u64,
    /// Rows served without re-running their component or block
    /// (`render_into` skipped because revision/width/theme matched). A hit at
    /// an unchanged position with a clean raw canvas is served without any
    /// per-row comparison; otherwise the hit compares before copying.
    pub cached_rows: u64,
    /// Bytes actually written from a component row cache into the frame
    /// canvas. A cache hit whose frame rows already hold the cached bytes
    /// writes nothing; a changed component writes only the rows that differ.
    pub cache_copy_bytes: u64,
    /// Cache-miss renders that had to allocate a fresh `Vec<String>` (the
    /// component's first versioned render).
    pub cache_buffer_allocs: u64,
    /// Cache-miss renders that reused the slot's existing row buffer
    /// (`clear`/`rewind` in place instead of a fresh `Vec`).
    pub cache_buffer_reuses: u64,
    pub snapshot_rows: u64,
    pub snapshot_bytes: u64,
    pub diff_scanned_rows: u64,
    /// Rows the regular path proved unchanged from the exact dirty-row
    /// markers and skipped comparing. See the struct docs.
    pub diff_skipped_rows: u64,
    /// Distinct frame rows covered by this frame's dirty interval set AFTER
    /// adjacent/overlapping ranges were coalesced. This is the set the frame
    /// builder had to assemble/compare (plus the pending marks carried into
    /// the frame); a steady frame reports zero, and a full-repaint path
    /// (resize, invalidate, scrolled viewport) publishes its written row
    /// count here instead.
    pub dirty_rows: u64,
    /// How many existing dirty intervals were absorbed by later marks while
    /// building this frame's set: N adjacent single-row marks merge into one
    /// interval and report `N - 1` here (a mark bridging two intervals
    /// reports two). Zero means every mark found an empty slot.
    pub dirty_ranges_merged: u64,
    pub reset_rows: u64,
}

/// The atomics behind [`FrameWork`] (relaxed: counters, not synchronization).
struct FrameWorkCounters {
    rebuilt_rows: AtomicU64,
    rebuilt_blocks: AtomicU64,
    rerendered_rows: AtomicU64,
    cached_rows: AtomicU64,
    cache_copy_bytes: AtomicU64,
    cache_buffer_allocs: AtomicU64,
    cache_buffer_reuses: AtomicU64,
    snapshot_rows: AtomicU64,
    snapshot_bytes: AtomicU64,
    diff_scanned_rows: AtomicU64,
    diff_skipped_rows: AtomicU64,
    dirty_rows: AtomicU64,
    dirty_ranges_merged: AtomicU64,
    reset_rows: AtomicU64,
}

static FRAME_WORK: FrameWorkCounters = FrameWorkCounters {
    rebuilt_rows: AtomicU64::new(0),
    rebuilt_blocks: AtomicU64::new(0),
    rerendered_rows: AtomicU64::new(0),
    cached_rows: AtomicU64::new(0),
    cache_copy_bytes: AtomicU64::new(0),
    cache_buffer_allocs: AtomicU64::new(0),
    cache_buffer_reuses: AtomicU64::new(0),
    snapshot_rows: AtomicU64::new(0),
    snapshot_bytes: AtomicU64::new(0),
    diff_scanned_rows: AtomicU64::new(0),
    diff_skipped_rows: AtomicU64::new(0),
    dirty_rows: AtomicU64::new(0),
    dirty_ranges_merged: AtomicU64::new(0),
    reset_rows: AtomicU64::new(0),
};

/// Canvas work counters behind [`Rows`] — the second half of the
/// [`FrameWork`] measurement seam (alongside
/// [`ToolMemoWork`](crate::messages::ToolMemoWork) for the tool block's
/// memos): relaxed adds per row claimed, per row the row POOL had to grow for,
/// and per whole-row copy/reuse.
///
/// A steady frame has `pool_growth == 0` (the pool is already sized), but it
/// is NOT true that `row_write_bytes == 0` for every clean frame: the
/// component-cache path now compares each cached row with the frame canvas via
/// [`Rows::push`], so a row that changed is still written (and a dock that
/// repaints its spinner writes its own rows). What the cache eliminated is the
/// UNCONDITIONAL copy: cached rows that already match the canvas land in
/// `row_reuse_bytes`, not `row_write_bytes`, and [`Rows::append_cached`]
/// reports the bytes it actually wrote. Any allocation a frame reports while
/// its memos did not rebuild is attributable here.
#[doc(hidden)]
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct RowsWork {
    /// Rows claimed through [`Rows`] across every canvas of the frame: a
    /// steady frame claims one per frame row, while a cache-miss content
    /// frame also claims the rows it writes into the component/block render
    /// target before copying them into the frame canvas (so the count can
    /// exceed the frame height — it is not a frame-height claim).
    pub row_writes: u64,
    /// Bytes actually copied into pooled row buffers by the whole-row writes
    /// ([`Rows::push`] / [`Rows::push_fmt`] / [`Rows::append_cached`]) since
    /// the last reset. Before the copy-on-change fast path, every cached body
    /// line was copied out of its cache slot on every frame.
    ///
    /// Construction through [`Rows::line_mut`] / [`Rows::line_at`] is not
    /// counted here — those rows are built in place by the component itself
    /// (the editor/dock path), not copied from a cache.
    pub row_write_bytes: u64,
    /// Bytes of whole-row writes served by the pooled row that already held
    /// exactly those bytes (no clear, no copy). Cached rows that match the
    /// frame canvas land here; it is the avoided half of `row_write_bytes`.
    pub row_reuse_bytes: u64,
    /// Rows served by the exact-content reuse path (subset of `row_writes`).
    pub rows_reused: u64,
    /// Rows newly appended to the pool (`String::new()` + a `Vec` push) —
    /// zero on a frame whose row count did not grow past the pool.
    pub pool_growth: u64,
    /// Bytes compared by [`Rows::push`]'s exact-content reuse check. This is
    /// the exact byte-scan count (equal-length rows scan until the first
    /// differing byte; a length mismatch scans no bytes) — not a `min(len)`
    /// upper bound. A steady cache hit served at an unchanged frame position
    /// with a clean raw canvas skips the comparison entirely and reports
    /// zero here; a moved/decorated canvas reports only the rows it served.
    pub row_compare_bytes: u64,
    /// Rows reclaimed from the canvas by [`Rows::skip_unchanged`] without a
    /// byte compare or copy. A streaming block's final prefix lands here: it
    /// was painted by an earlier frame and is append-stable, so only the
    /// added/changed tail rows are compared on the next delta.
    pub rows_carried: u64,
}

/// The atomics behind [`RowsWork`].
struct RowsWorkCounters {
    row_writes: AtomicU64,
    row_write_bytes: AtomicU64,
    row_reuse_bytes: AtomicU64,
    rows_reused: AtomicU64,
    pool_growth: AtomicU64,
    row_compare_bytes: AtomicU64,
    rows_carried: AtomicU64,
}

static ROWS_WORK: RowsWorkCounters = RowsWorkCounters {
    row_writes: AtomicU64::new(0),
    row_write_bytes: AtomicU64::new(0),
    row_reuse_bytes: AtomicU64::new(0),
    rows_reused: AtomicU64::new(0),
    pool_growth: AtomicU64::new(0),
    row_compare_bytes: AtomicU64::new(0),
    rows_carried: AtomicU64::new(0),
};

// ---------------------------------------------------------------------------
// Dirty block/row intervals (DIRTY2)
// ---------------------------------------------------------------------------

/// One coalesced dirty interval in absolute FRAME row coordinates.
///
/// `block` records the block that first marked the interval so a frame test
/// or probe can attribute a range without re-deriving it from the block
/// caches. Ranges are sorted, non-overlapping and non-adjacent (a range that
/// touches the next one is merged into it), so walking [`DirtyRanges::ranges`]
/// visits every dirty row exactly once.
#[doc(hidden)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DirtyRange {
    /// Packed `(component_index, block_index)` of the first block that marked
    /// the interval; [`u64::MAX`] for a whole-frame fallback.
    pub block: u64,
    /// First dirty frame row (inclusive).
    pub start: usize,
    /// One past the last dirty frame row (exclusive).
    pub end: usize,
}

/// A sorted set of dirty row intervals with adjacent/overlapping coalescing.
///
/// This is the DIRTY2 core primitive: producers mark a block id plus a row
/// range (`mark` / `mark_row`), repeated marks for the same block within one
/// frame are idempotent (latest state wins — the interval is the union, the
/// block id is the first contributor), and any mark that touches an existing
/// interval merges into it. [`DirtyRanges::rows`] is the number of distinct
/// dirty rows after merging, [`DirtyRanges::merges`] counts how many existing
/// intervals later marks absorbed (100 adjacent single-row marks => one
/// interval, 99 merges).
#[doc(hidden)]
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct DirtyRanges {
    ranges: Vec<DirtyRange>,
    /// Coalescing insertions (see [`DirtyRanges::merges`]).
    merges: u64,
    /// Marks accepted (empty marks included) since construction/reset.
    marks: u64,
}

/// Bounded latest-wins input queue for producers that must never wait on a
/// frame build (the AI token ingest path is the intended caller).
///
/// A producer records the block id plus its newest revision/row range; if the
/// same block is already pending, the old entry is REPLACED (latest state
/// wins) instead of growing the queue. When the block budget is exceeded the
/// queue collapses to a single whole-frame marker, so memory stays bounded
/// and the next frame simply re-renders everything. [`DirtyInbox::drain`] is
/// O(pending blocks) and never acquires the render lock; the renderer drains
/// it once per frame and merges the result into its [`DirtyRanges`].
#[doc(hidden)]
#[derive(Debug)]
pub struct DirtyInbox {
    inner: Mutex<DirtyInboxState>,
    capacity: usize,
}

#[derive(Debug, Default)]
struct DirtyInboxState {
    /// block id -> latest revision (only the newest value is retained).
    blocks: Vec<(u64, u64)>,
    /// Whole-frame fallback was requested (overflow or a full invalidate).
    overflow: bool,
    pushes: u64,
    coalesced: u64,
}

/// Snapshot returned by [`DirtyInbox::drain`].
#[doc(hidden)]
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct DirtyInboxBatch {
    /// Latest `(block, revision)` pairs, in first-push order.
    pub blocks: Vec<(u64, u64)>,
    /// The producer exceeded the bound (or marked the whole frame): the
    /// consumer treats every row as dirty.
    pub overflow: bool,
}

/// Reusable row canvas for [`Component::render_into`].
///
/// The renderer owns one pool of row buffers per frame slot and rewinds it
/// every frame: a row whose content did not change is left untouched, and a
/// changed row is rewritten in place (`clear` + write) instead of being
/// allocated, so a component that migrated off the `Vec<String>` `render`
/// path allocates nothing per frame and a steady frame copies no transcript
/// bytes back into the pool. Only the `next` rows appended since
/// [`Rows::rewind`] belong to the frame — any tail a longer earlier frame left
/// in the pool is [`Rows::trim`]med off, and no accessor reaches past `next`,
/// so stale pooled content can never reach the diff.
pub struct Rows<'a> {
    lines: &'a mut Vec<String>,
    /// First row index owned by this canvas (0 for a whole frame; the
    /// transcript's end when a component renders after an already-assembled
    /// prefix). `next` is absolute so components that read [`Rows::len`] as a
    /// frame row (the dock's mouse layout, the scrollbar wrapper) keep working.
    base: usize,
    next: usize,
    /// This canvas's own work counters (the process-wide [`RowsWork`] also
    /// aggregates every canvas; a frame test reads this instance's copy so it
    /// is unaffected by other tests/frames running in parallel).
    work: RowsWork,
    /// Absolute row indices this canvas wrote (appended or changed) since the
    /// last `rewind`. The frame builder folds these into the regular mode's
    /// dirty-row markers, so an unchanged row is never compared twice (the
    /// exact-content check that found it unchanged IS the comparison).
    ///
    /// The first [`CHANGED_INLINE`] indices are held inline so a steady frame
    /// (which records zero changed rows) and the common one-to-few-row edits
    /// (cursor tick, one transcript row) never touch the heap. A content frame
    /// that rewrites more rows spills into `changed_overflow`; that allocation
    /// is paid only by frames that actually changed many rows.
    changed: [usize; CHANGED_INLINE],
    changed_len: usize,
    changed_overflow: Vec<usize>,
    /// Whether this canvas publishes into the process-wide [`RowsWork`].
    /// `false` for scratch canvases used to probe a component's output (the
    /// header's revision hash), which must not appear as frame work.
    count_global: bool,
    /// Rows advanced over by [`Rows::skip_unchanged`] on this canvas: rows
    /// whose pooled bytes are known (by the caller's append-stable contract)
    /// to already hold the exact output, so no compare or copy ran. The frame
    /// builder uses this to skip the same prefix in its canvas pass.
    carried_rows: u64,
}

/// Inline capacity of [`Rows`]' dirty-row list. A steady frame records no
/// entries; real deltas are one row (spinner/cursor) or a handful (an entry's
/// block). Both stay inline, so the canvas allocates nothing on those frames.
const CHANGED_INLINE: usize = 16;

impl<'a> Rows<'a> {
    /// Wrap a row pool. The pool starts rewound (the frame is empty); its
    /// existing rows are only ever reused by index.
    pub fn new(lines: &'a mut Vec<String>) -> Self {
        Self {
            lines,
            base: 0,
            next: 0,
            work: RowsWork::default(),
            changed: [0; CHANGED_INLINE],
            changed_len: 0,
            changed_overflow: Vec::new(),
            count_global: true,
            carried_rows: 0,
        }
    }

    /// A throwaway canvas whose work does not reach the process-wide
    /// [`RowsWork`] counters (revision probes; see
    /// [`Component::content_revision`]).
    #[doc(hidden)]
    pub fn unmeasured(lines: &'a mut Vec<String>) -> Self {
        Self {
            lines,
            base: 0,
            next: 0,
            work: RowsWork::default(),
            changed: [0; CHANGED_INLINE],
            changed_len: 0,
            changed_overflow: Vec::new(),
            count_global: false,
            carried_rows: 0,
        }
    }

    /// Wrap a row pool positioned after `start` rows already assembled in it:
    /// the component writes at `start..` and [`Rows::len`] reports absolute
    /// frame rows, exactly like a whole-frame canvas. Existing rows below
    /// `start` are never read nor claimed.
    pub fn at(lines: &'a mut Vec<String>, start: usize) -> Self {
        if start > lines.len() {
            lines.resize_with(start, String::new);
        }
        Self {
            lines,
            base: start,
            next: start,
            work: RowsWork::default(),
            changed: [0; CHANGED_INLINE],
            changed_len: 0,
            changed_overflow: Vec::new(),
            count_global: true,
            carried_rows: 0,
        }
    }

    /// Absolute row indices written on this canvas since the last rewind.
    /// Duplicates are possible (a row may be pushed and then painted in
    /// place); callers that need a set sort/dedup it.
    pub fn changed_rows(&self) -> &[usize] {
        if self.changed_overflow.is_empty() {
            &self.changed[..self.changed_len]
        } else {
            &self.changed_overflow
        }
    }

    /// Record one dirty row index, filling the inline list first and spilling
    /// into the heap only when a single frame rewrites more than
    /// [`CHANGED_INLINE`] rows.
    #[inline]
    fn record_changed(&mut self, index: usize) {
        if !self.changed_overflow.is_empty() {
            self.changed_overflow.push(index);
        } else if self.changed_len < CHANGED_INLINE {
            self.changed[self.changed_len] = index;
            self.changed_len += 1;
        } else {
            self.changed_overflow.reserve(CHANGED_INLINE * 2);
            self.changed_overflow
                .extend_from_slice(&self.changed[..CHANGED_INLINE]);
            self.changed_overflow.push(index);
            self.changed_len = 0;
        }
    }

    /// This canvas's counters as of now (rows claimed, bytes copied, bytes
    /// served by exact-content reuse).
    pub fn work(&self) -> RowsWork {
        self.work
    }

    /// Start a new frame: the pool keeps every row buffer it holds.
    pub fn rewind(&mut self) {
        self.next = self.base;
        self.changed_len = 0;
        self.changed_overflow.clear();
        self.carried_rows = 0;
    }

    /// Advance over `count` pooled rows whose bytes are already the exact
    /// output the caller is producing — no compare, no copy, no dirty mark.
    ///
    /// This is the streaming-block fast path: a Markdown body only appends,
    /// its final prefix lines are append-stable, and the block's row pool was
    /// painted by the previous frame. Re-pushing those prefix rows through
    /// [`Rows::push`] would compare every row (O(block bytes)) on every
    /// delta; skipping them keeps the per-delta canvas pass at the mutable
    /// tail. The caller MUST prove the pooled rows still hold its previous
    /// output (row count/start + boundary content); a mismatched pool must
    /// fall back to the ordinary push path.
    #[doc(hidden)]
    pub fn skip_unchanged(&mut self, count: usize) {
        debug_assert!(
            self.next.saturating_add(count) <= self.lines.len(),
            "skip_unchanged past the pooled rows: {} + {} > {}",
            self.next,
            count,
            self.lines.len()
        );
        let end = self.next.saturating_add(count).min(self.lines.len());
        let carried = end - self.next;
        self.next = end;
        self.carried_rows += carried as u64;
        self.work.rows_carried += carried as u64;
    }

    /// Advance over `count` pooled rows whose bytes are already the exact
    /// output the caller is producing and that are NOT part of the
    /// append-stable carried prefix the component reported. This is the
    /// frame-assembly fast path for a changed block's unchanged rows: the
    /// caller proved the canvas still holds the previous frame's raw bytes at
    /// this position, so the rows need neither a compare nor a copy. Unlike
    /// [`Rows::skip_unchanged`] this does not report the rows as carried (they
    /// were re-rendered by the block/component; only the paged-in canvas
    /// copy is skipped).
    #[doc(hidden)]
    pub fn skip_clean(&mut self, count: usize) {
        let end = self.next.saturating_add(count).min(self.lines.len());
        self.next = end;
    }

    /// Rows [`Rows::skip_unchanged`] advanced over on this canvas since the
    /// last rewind.
    #[doc(hidden)]
    pub fn carried_rows(&self) -> u64 {
        self.carried_rows
    }

    /// Number of rows currently held by the pool (including rows of the
    /// previous frame this canvas has not reclaimed yet). Used by the
    /// streaming-block fast path to prove the previous emission is present
    /// before skipping it.
    #[doc(hidden)]
    pub fn pool_len(&self) -> usize {
        self.lines.len()
    }

    /// Read a pooled row by absolute index. Only for validation of a
    /// streaming block's previous emission; components should use
    /// [`Rows::line_at`] for their current frame rows.
    #[doc(hidden)]
    pub fn pooled_row(&self, index: usize) -> Option<&str> {
        self.lines.get(index).map(String::as_str)
    }

    /// Absolute row index just past the rows this canvas wrote (the frame
    /// height for a whole-frame canvas; the frame row after the component for
    /// an [`Rows::at`] canvas).
    pub fn len(&self) -> usize {
        self.next
    }

    /// Whether this canvas has no rows yet.
    pub fn is_empty(&self) -> bool {
        self.next == self.base
    }

    /// Drop the pool's rows past the frame end (a shorter frame than the one
    /// the pool was recycled from must not leave unreachable rows behind).
    ///
    /// Only for a canvas that OWNS its `Vec` (a private component row buffer).
    /// A [`Rows::at`] slice shares the vector with the components rendered
    /// after it, so trimming at that component's end would throw away their
    /// recycled rows; the frame builder trims the shared canvas once, after
    /// the last component (see `TuiCore::frame_lines`).
    pub fn trim(&mut self) {
        self.lines.truncate(self.next);
        if self.changed_overflow.is_empty() {
            let mut write = 0;
            for read in 0..self.changed_len {
                let index = self.changed[read];
                if index < self.next {
                    self.changed[write] = index;
                    write += 1;
                }
            }
            self.changed_len = write;
        } else {
            self.changed_overflow.retain(|index| *index < self.next);
        }
    }

    /// Append one row, copying `s` into the pooled slot unless the slot
    /// already holds exactly `s`.
    ///
    /// The exact-content check is the steady-frame fast path: the frame pool
    /// is recycled across frames (and the component caches hand back the same
    /// line every frame), so a row that did not change keeps its pooled bytes
    /// instead of being cleared and copied again. Byte-for-byte the row is
    /// still exactly `s` — the check only skips a redundant write. A changed
    /// or first-time row is cleared and copied as before.
    pub fn push(&mut self, s: &str) {
        let index = self.next;
        if index == self.lines.len() {
            self.work.pool_growth += 1;
            self.lines.push(String::new());
        }
        self.next = index + 1;
        self.work.row_writes += 1;
        let row = &mut self.lines[index];
        // Exact compare count: a length mismatch compares no bytes; an
        // equal-length row scans until the first differing byte (or the end
        // when identical). The old `min(len)` heuristic over-reported
        // different-length rows and under-described early mismatches.
        let (equal, scanned) = if row.len() != s.len() {
            (false, 0)
        } else if row == s {
            // The common steady-frame path uses the optimized string
            // comparison; only the equal-length but different case pays the
            // prefix scan that makes the counter exact.
            (true, row.len() as u64)
        } else {
            let common = row
                .as_bytes()
                .iter()
                .zip(s.as_bytes())
                .position(|(left, right)| left != right)
                .map_or(row.len(), |position| position + 1);
            (false, common as u64)
        };
        self.work.row_compare_bytes += scanned;
        if equal {
            self.work.rows_reused += 1;
            self.work.row_reuse_bytes += s.len() as u64;
            return;
        }
        row.clear();
        row.push_str(s);
        self.record_changed(index);
        self.work.row_write_bytes += s.len() as u64;
    }

    /// [`Rows::push`] without the throwaway formatted `String`. The formatted
    /// row is always built from scratch, so the pooled slot is cleared first.
    pub fn push_fmt(&mut self, args: std::fmt::Arguments<'_>) {
        let index = self.next;
        let row = self.claim();
        row.clear();
        let _ = std::fmt::Write::write_fmt(row, args);
        let written = row.len() as u64;
        self.record_changed(index);
        self.work.row_write_bytes += written;
    }

    /// Append a whole cached row slice, reusing pooled rows whose bytes are
    /// already exact and copying only the rows that differ. Returns the bytes
    /// actually written.
    ///
    /// The cache is authoritative for the component's output, but the frame
    /// canvas is recycled independently: on a cache hit at an unchanged
    /// position it already holds the same row (the previous frame's raw row),
    /// and on a content change most of a re-rendered band is unchanged. The
    /// per-row equality check turns those into a compare-only reuse instead of
    /// an unconditional `clear + push_str` of the whole band. A moved row (or
    /// a genuinely changed one) is still copied; the returned byte count is
    /// what [`FrameWork::cache_copy_bytes`] reports.
    pub fn append_cached(&mut self, rows: &[String]) -> u64 {
        let mut written = 0u64;
        for source in rows {
            let before = self.work.row_write_bytes;
            self.push(source.as_str());
            written += self.work.row_write_bytes - before;
        }
        written
    }

    /// Mutable access to the row the canvas cursor sits on — the row most
    /// recently appended by [`Rows::push`] / [`Rows::push_fmt`] — for
    /// padding/painting it in place. Appends an empty row first when this
    /// canvas has none yet (the recycled slot is cleared), so a component can
    /// claim a fresh row with `out.push("")` and then build it here from
    /// scratch.
    pub fn line_mut(&mut self) -> &mut String {
        if self.next == self.base {
            let index = self.next;
            self.record_changed(index);
            let row = self.claim();
            row.clear();
            return row;
        }
        let index = self.next - 1;
        self.record_changed(index);
        &mut self.lines[index]
    }

    /// Mutable access to a row already written in the current frame
    /// (containers paint a child's rows in place once the child rendered).
    ///
    /// # Panics
    ///
    /// Panics when `index` names a row outside the current frame — reaching
    /// a pooled row from an earlier frame would surface stale content.
    pub fn line_at(&mut self, index: usize) -> &mut String {
        assert!(
            index < self.next,
            "row {index} is not part of the current frame"
        );
        self.record_changed(index);
        &mut self.lines[index]
    }

    /// Claim the next pooled row: grow the pool when needed and bump the
    /// counters, but leave the row's bytes untouched — [`Rows::push`] reuses
    /// them when they already match, and the from-scratch builders
    /// ([`Rows::push_fmt`], [`Rows::line_mut`]) clear explicitly.
    fn claim(&mut self) -> &mut String {
        let index = self.next;
        if index == self.lines.len() {
            self.work.pool_growth += 1;
            self.lines.push(String::new());
        }
        self.next = index + 1;
        self.work.row_writes += 1;
        &mut self.lines[index]
    }
}

/// A component renders itself to ANSI lines for the given width.
/// Invalidate clears cached state; the trait matches upstream
/// `Component { render, invalidate }` (input handling stays in the event
/// loop for the pir port).
pub trait Component: Send {
    fn render(&self, width: usize) -> Vec<String>;

    /// Render into the recycled row canvas. The default bridge copies the
    /// [`Component::render`] lines into `out`, so a component that has not
    /// migrated keeps byte-identical output; migrating it means writing the
    /// rows here directly (no per-frame `Vec`/`String` of its own).
    fn render_into(&self, width: usize, out: &mut Rows<'_>) {
        for line in self.render(width) {
            out.push(&line);
        }
    }

    /// Cheap monotone revision of everything [`Component::render_into`] reads
    /// besides `width` and the global theme generation.
    ///
    /// The frame renderer ([`TuiCore::frame_lines`]) caches a component's
    /// rendered rows keyed on `(revision, width, theme)`. While the revision
    /// is unchanged it serves those rows without calling `render_into` — a
    /// spinner tick or cursor move then re-renders only the dock, while the
    /// transcript band is served from the cache. A hit at the same frame
    /// position whose raw canvas is still clean is served without touching a
    /// row; a hit whose position moved (or whose canvas was decorated/clamped)
    /// compares the cached rows and copies only the changed ones. `None` (the
    /// default) opts the component OUT of the cache and keeps the per-frame
    /// render. Components with a per-entry output should implement
    /// [`Component::content_blocks`] so a content frame re-renders only the
    /// changed block.
    ///
    /// Implementors must bump the value whenever the rendered bytes can
    /// change (content edits, expansion state, hidden labels, ...). The
    /// renderer already keys on the width and the process theme generation;
    /// a component with other global inputs must fold them into the revision.
    fn content_revision(&self) -> Option<u64> {
        None
    }

    /// Optional per-entry/changed-block decomposition for a component whose
    /// output is a sequence of independently cacheable blocks (the transcript:
    /// one block per materialized `ChatEntry`).
    ///
    /// Returning `Some(revisions)` makes [`TuiCore::frame_lines`] cache the
    /// rows of each block separately and call [`Component::render_block_into`]
    /// only for blocks whose revision moved — a streaming delta or one settled
    /// tool block re-renders that block alone, while the rest of the band is
    /// served from the block row caches. A block revision must move whenever
    /// that block's rendered bytes can change; width and theme are already
    /// frame-cache keys. `None` (the default) keeps the whole-component cache
    /// from [`Component::content_revision`].
    ///
    /// A block component must keep its block count stable between calls that
    /// return the same `Some`; the frame renderer caches block rows aligned by
    /// index and treats a shortened list as a component shrink.
    fn content_blocks(&self) -> Option<std::sync::Arc<[u64]>> {
        None
    }

    /// Optional identity of the origin the [`Component::content_blocks`]
    /// sequence is anchored at (e.g. the absolute index of the first
    /// materialized block and the block count, mixed into one hash).
    ///
    /// The frame assembler serves an unchanged block from its row cache by
    /// POSITION; a block that MOVED between positions (a window slide, a
    /// paged prepend) is found again through a per-frame revision index. That
    /// index costs one allocation per materialized block, so it is only
    /// built when the origin may have moved: two consecutive frames that
    /// report the same `Some(origin)` with the same geometry cannot have
    /// moved a block, and every block that did change content re-renders in
    /// place (byte-identical to a reused row, since equal revisions imply
    /// byte-identical rows at this width/theme). `None` (the default) keeps
    /// the conservative always-index behavior; returning `Some` must be
    /// derived from the block sequence's own identity, never from content.
    fn content_blocks_origin(&self) -> Option<u64> {
        None
    }

    /// Render block `index` into the recycled row canvas. Only called when
    /// [`Component::content_blocks`] returned `Some` and that block's revision
    /// moved (or its position changed). The default delegates to
    /// [`Component::render_into`], which is only correct for single-block
    /// components.
    fn render_block_into(&self, _index: usize, width: usize, out: &mut Rows<'_>) {
        self.render_into(width, out);
    }

    fn invalidate(&self) {}
}

/// One addressable rectangle of the main (regular-mode) screen, in 0-based
/// screen cells. The main screen has no layout tree of hit-tested components
/// (the alt-screen family owns that), so the event loop publishes what the last
/// frame painted — the editor block, an open selector, a dialog — as these
/// regions and the click router resolves a press by the smallest region that
/// contains it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MouseRegion {
    /// The text editor's border-framed block: `row` is the top border,
    /// `row + 1` the first CONTENT row.
    Editor {
        row: usize,
        height: usize,
        col: usize,
        width: usize,
    },
    /// An open selector/dialog overlay painted into the editor slot: a click
    /// selects the row at `row + y`.
    Selector { row: usize, height: usize },
    /// The autocomplete popup above the editor: a click selects an item.
    Autocomplete { row: usize, height: usize },
}

/// The painted dock's row geometry for the mouse router (W11-C): where the
/// editor block and any overlay in its slot landed in the LAST frame, in
/// absolute FRAME rows (the event loop maps a screen cell through
/// [`TuiCore::screen_row_to_buffer_row`] first). `None` when the frame has not
/// painted them yet (the first frame, or an overlay layout the router does
/// not hit-test).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct DockMouseLayout {
    /// Frame row of the editor block's top border (the region spans
    /// `editor_height` rows below it).
    pub editor_row: usize,
    /// Rows the editor block painted (top border + content + bottom border).
    pub editor_height: usize,
    /// Frame row of the first row painted INTO the editor slot when an
    /// overlay replaced the editor (`None` while the editor is shown).
    pub overlay_row: Option<usize>,
    /// Rows that overlay painted.
    pub overlay_height: usize,
    /// Frame row of the autocomplete popup's first item row, when one is
    /// painted below the editor. The popup paints BELOW the editor block
    /// (upstream's editor component appends it after the bottom border), so
    /// its rows never overlap the editor region.
    pub autocomplete_row: Option<usize>,
    /// Item rows the popup painted (the trailing `(n/m)` scroll counter is
    /// not an item and is excluded).
    pub autocomplete_height: usize,
}

/// The flattened block layout of a [`Container`]'s current children: the
/// cumulative exclusive end offset of every child's block list. Filled once
/// by [`Component::content_blocks`] and consumed by
/// [`Component::render_block_into`], so rendering block `k` does not re-expand
/// every preceding child's block list (the cold-frame O(N²) metadata walk).
struct BlockLayout {
    child_count: usize,
    ends: Vec<usize>,
}

/// A vertical container: children render top-to-bottom
/// (upstream `Container`).
#[derive(Default)]
pub struct Container {
    children: Vec<Box<dyn Component>>,
    /// Cached block layout for the current child list; invalidated by every
    /// structural mutation. `None` means `render_block_into` must expand the
    /// block lists itself (a direct caller that skipped `content_blocks`).
    block_layout: Mutex<Option<BlockLayout>>,
}

/// Background painter shared by `Text` (upstream style fn).
type BgPainter = Arc<dyn Fn(&str) -> String + Send + Sync>;

/// The transcript side of upstream `ScrollView`'s width handling: with
/// `scrollbar: "always"` the view renders its child at `width - 1` and pads
/// every line with one trailing space, reserving the last column for the
/// scrollbar (`ScrollView.getContentWidth` + `ScrollView.render`); every other
/// mode renders the child at the full width. At `width == 1` upstream keeps
/// the full width (`getContentWidth`'s `width > 1` guard) and pads nothing.
///
/// The fullscreen viewport wraps its transcript content in this component
/// (`terminal.rs`, mirroring upstream `createChatViewport`, which wraps the
/// document container); the dock stays a sibling and keeps the full width,
/// exactly like the upstream `VStack` above the transcript.
pub struct ReservedScrollbarColumn {
    child: Box<dyn Component>,
    reserve: bool,
    /// Runtime-mutable reserve (the interactive loop's `switchTuiMode`): when
    /// present it overrides `reserve`, so a mode switch takes effect on the
    /// next frame without rebuilding the component tree.
    live_reserve: Option<Arc<std::sync::atomic::AtomicBool>>,
}

/// The unpainted [`Text`] rows memo ([`Text::render_into`]).
///
/// The rows are a pure function of exactly four inputs — the text CONTENT, the
/// frame `width` and the two padding fields — so a steady frame re-pushes the
/// stored rows instead of re-wrapping the text (one `Vec` plus one `String`
/// per visual line, per frame; the transcript's `Notice`/`Raw` entries pay
/// this on every frame of the whole session). The text is keyed by CONTENT:
/// the stored buffer's address could be recycled for a later, different text,
/// while a content compare cannot alias. The key holds the text (one copy) so
/// the compare never touches the component's lock twice.
///
/// Only populated while the component has no background painter: a `bg`
/// closure is an arbitrary, extension-supplied function whose result cannot be
/// keyed, so a painted `Text` keeps re-rendering every frame (the pre-memo
/// behavior) and never reads this slot. A `bg` installed after an unpainted
/// frame therefore cannot serve stale unpainted rows; a later `set_bg(None)`
/// may serve them again, which is byte-exact (the rows never depended on the
/// painter).
struct TextRowsCache {
    text: String,
    width: usize,
    padding_x: usize,
    padding_y: usize,
    rows: Vec<String>,
}

/// Static text with padding and an optional background painter
/// (upstream `Text`).
pub struct Text {
    text: Mutex<String>,
    padding_x: usize,
    padding_y: usize,
    bg: Mutex<Option<BgPainter>>,
    /// Memoized unpainted rows (see [`TextRowsCache`]).
    rows: Mutex<Option<TextRowsCache>>,
}

/// An empty spacer of N rows (upstream `Spacer`).
pub struct Spacer {
    rows: usize,
}

/// A full-width horizontal rule (upstream `DynamicBorder`).
pub struct DynamicBorder;

/// A padded, background-painted container (upstream `Box`).
pub struct BoxContainer {
    children: Vec<Box<dyn Component>>,
    padding_x: usize,
    padding_y: usize,
    bg: Arc<dyn Fn(&str) -> String + Send + Sync>,
}

/// Frames the asynchronous writer queue holds before it starts dropping the
/// oldest pending frame. One frame is one [`Terminal::write`] chunk (the
/// renderer emits one chunk per repaint): eight frames cover the ~16ms render
/// cadence across a console stall of roughly 130ms, and past that the newest
/// frame wins.
#[doc(hidden)]
pub const WRITER_QUEUE_CAPACITY: usize = 8;

/// Bound on the teardown wait for the async queue ([`TuiCore::stop`] and
/// [`TerminalRestoreGuard`](crate::terminal::TerminalRestoreGuard)): the final
/// cursor placement must not be written before the last frame, but the teardown
/// path itself must never block indefinitely.
pub(crate) const STOP_FLUSH_TIMEOUT: Duration = Duration::from_millis(250);

/// Any byte sink the terminal writer can own: the process stdout in
/// production, a recording or blocking sink in the output-writer tests.
pub trait TerminalSink: std::io::Write + Send + 'static {}

impl<T: std::io::Write + Send + 'static> TerminalSink for T {}

/// One owned chunk waiting for the writer thread.
struct PendingFrame {
    /// Monotonically increasing enqueue sequence (1-based).
    seq: u64,
    bytes: Vec<u8>,
}

/// Shared state between [`Terminal`] (producer) and the `pir-tui-writer`
/// thread (consumer). The mutex only guards queue bookkeeping — no I/O is
/// ever performed while it is held, so a stalled sink cannot block a
/// producer's `enqueue`.
pub(crate) struct OutputWriter {
    state: Mutex<WriterState>,
    /// Signalled when a frame is queued, a write completes, or the queue is
    /// closed. Only [`OutputWriter::flush_bounded`] waits here.
    drained: Condvar,
    capacity: usize,
    /// Bumped whenever a queued frame is dropped. A dropped frame never
    /// reached the terminal, so the renderer's diff baseline (which describes
    /// the last frame it BUILT) no longer describes the screen; the next
    /// render must full-repaint. Kept outside `state` so the renderer can
    /// poll it without the writer lock.
    drop_epoch: AtomicU64,
}

struct WriterState {
    queue: std::collections::VecDeque<PendingFrame>,
    /// Last sequence handed out (0 = nothing enqueued yet).
    enqueued_seq: u64,
    /// Every frame with `seq <= settled_seq` has been written or dropped.
    settled_seq: u64,
    /// Frames dropped because the queue was full (diagnostics / tests).
    dropped_frames: u64,
    /// The owning [`Terminal`] is gone; the writer drains the queue and exits.
    closed: bool,
}

/// Terminal geometry + raw mode handle.
pub struct Terminal {
    /// Cached columns; updated via [`Terminal::set_size`] from the
    /// `Event::Resize` handler (P1-5).
    columns: Mutex<usize>,
    rows: Mutex<usize>,
    /// Bounded async frame queue + `pir-tui-writer` thread. `None` only when
    /// the writer thread could not be spawned; [`Terminal::write`] then uses
    /// the direct path.
    writer: Option<Arc<OutputWriter>>,
    /// Synchronous direct-write sink for setup/teardown sequences (and the
    /// no-thread fallback). Separate from the writer thread's sink so the
    /// restore path never queues behind a stalled frame write.
    direct_out: Mutex<Box<dyn TerminalSink>>,
    /// OSC 7501 program-status negotiation (upstream `ProcessTerminal`'s
    /// `programStatus` / `programStatusSupported` / `programStatusQueryPending`).
    program_status: Mutex<ProgramStatusNegotiation>,
    /// `PI_TUI_WRITE_LOG` transcript of everything written to the terminal
    /// (upstream `ProcessTerminal.write`'s `appendFileSync`); disabled unless
    /// the environment names a path or directory.
    /// Shared so the clipboard OSC 52 sink can log + enqueue exactly like a
    /// frame write (see `Terminal::clipboard_sink`).
    write_log: std::sync::Arc<super::stdin_buffer::WriteLog>,
}

/// Upstream `SEGMENT_RESET` (tui.ts:423): the per-line reset the frame appends
/// to every row it writes (see [`TuiCore::append_line_reset`]). Also the
/// suffix the diff compares strip from the baseline, which carries exactly one
/// copy of it per written row.
const SEGMENT_RESET: &str = "\x1b[0m\x1b]8;;\x07";

/// One top-level content component's row cache, aligned by index with the
/// [`TuiCore::content`] vector.
///
/// A component that reports [`Component::content_revision`] is rendered into
/// `rows` only when `(revision, width, theme)` moves; a miss reuses the slot's
/// existing row buffer as the render target (no fresh `Vec<String>` per
/// content frame). A hit at the same start on a clean raw canvas is served
/// without touching a row; a moved/decorated hit re-appends through
/// [`Rows::append_cached`], which compares each row and copies only the rows
/// that changed. Components without a revision keep `revision == None` and
/// are rendered into the frame every time; their `rows` stays empty. A
/// component that reports [`Component::content_blocks`] gets one
/// [`FrameBlockSlot`] per block instead of one whole-component slot.
#[derive(Default)]
struct FrameComponentSlot {
    revision: Option<u64>,
    width: usize,
    theme: u64,
    /// Absolute frame row this component was placed at in the frame it
    /// produced. A cache hit at the same start with a clean raw canvas can be
    /// served without touching the pooled rows at all.
    start: usize,
    rows: Vec<String>,
    /// Per-block caches for a component that implements
    /// [`Component::content_blocks`]; empty for whole-component slots.
    blocks: Vec<FrameBlockSlot>,
    /// The [`Component::content_blocks_origin`] this slot's blocks were
    /// produced under (`None` for components that do not report one). The
    /// next frame compares it against the component's current origin to
    /// decide whether the cross-position block-reuse index must be built.
    origin: Option<u64>,
}

/// One independently cached block of a [`Component::content_blocks`]
/// component. `rows` is the block's own recycled render target, so a changed
/// block re-renders in place and an unchanged block is not touched.
struct FrameBlockSlot {
    revision: u64,
    /// Absolute frame row this block started at in the frame it produced.
    start: usize,
    rows: Vec<String>,
}

/// The differential main-screen renderer.
pub struct TuiCore {
    terminal: Arc<Terminal>,
    /// Full-frame component tree (chat content and the dock area).
    content: Mutex<Vec<Box<dyn Component>>>,
    /// OSC 7501 program-status reporter (upstream
    /// `interactive-mode.programStatus`); its sink writes through
    /// [`Terminal::set_program_status`].
    program_status_reporter: Mutex<ProgramStatusReporter>,
    previous_lines: Vec<String>,
    /// Recycle pool for the raw (undecorated) frame ([`TuiCore::frame_lines`]):
    /// the row buffers a frame that died this iteration retires, reused row by
    /// row through [`Rows`] instead of one fresh `String` per frame row. Never
    /// the live snapshot (`last_frame`) nor the live diff baseline
    /// (`previous_lines`) — both stay distinct buffers.
    frame_scratch: Vec<String>,
    /// Per-top-level-component rendered-row caches (see
    /// [`FrameComponentSlot`] and [`TuiCore::frame_lines`]). Cleared whenever
    /// the raw frame is invalidated so the next frame rebuilds everything.
    frame_slots: Vec<FrameComponentSlot>,
    /// Whether `frame_scratch` still holds the previous frame's RAW rows (no
    /// decorator paint, no width clamp). Only then may a cache hit at the same
    /// frame position skip the per-row exact-content comparison: the pooled
    /// row already holds the cached bytes. Any path that paints/clamps the
    /// work buffer clears it, and the next frame falls back to the comparing
    /// append.
    frame_scratch_raw: bool,
    /// Exact absolute row intervals whose raw bytes changed while building the
    /// most recent frame (`None` = markers unavailable because the pooled
    /// canvas was decorated/clamped and the row compares ran against stale
    /// bytes). Ranges are coalesced: a streaming tail, N adjacent block edits
    /// or a whole-frame fallback each travel as one interval, so the regular
    /// main-screen path clones/scans only the dirty rows and never expands the
    /// set into a per-row vector.
    last_frame_dirty: Option<DirtyRanges>,
    /// Dirty marks accumulated between frames (block id + row interval).
    /// `mark_dirty_rows` / `mark_dirty_block` / [`DirtyInbox`] producers only
    /// append here; the next [`TuiCore::render`] takes the set, coalesces it
    /// with the rows its block caches discover, and only the leftovers of a
    /// row-budget-deferred frame stay behind for the next frame. This is the
    /// latest-wins staging area that keeps AI ingest off the render path.
    pending_dirty: DirtyRanges,
    /// Rows (whole blocks) a previous frame deferred because it hit its row
    /// budget. Kept as packed block ids, not merged intervals: a merged
    /// interval loses the individual block ids, and the next frame must force
    /// each deferred block through `render_block_into` even when the range
    /// happened to coalesce with a processed neighbour.
    deferred_blocks: Vec<u64>,
    /// Blocks explicitly forced dirty (packed ids) even when their content
    /// revision did not move: the next frame re-runs `render_block_into` once
    /// for each and then drops the flag.
    pending_forced_blocks: Vec<u64>,
    /// Upper bound on distinct pending intervals before the set collapses to
    /// a whole-frame dirty marker (bounded latest-wins queue).
    dirty_range_cap: usize,
    /// Distinct dirty rows one frame may assemble before the rest is deferred
    /// to the next frame (0 = unlimited, the compatibility default). A live
    /// streaming tail is always below any sensible budget; a burst that
    /// touches a whole band degrades into bounded slices instead of one
    /// unbounded frame, and the deferred range stays pending (no token is
    /// lost because the component state is authoritative and revisions stay
    /// stale until their block is actually rebuilt).
    frame_row_budget: usize,
    /// Recycle pool for the windowed render path ([`TuiCore::render_scrolled`]):
    /// the buffer `previous_lines` retired one scrolled frame earlier, reused
    /// row by row (`clone_from`) instead of allocating a fresh painted frame
    /// every frame. Never the live diff baseline — that stays `previous_lines`.
    scrolled_scratch: Vec<String>,
    previous_width: usize,
    previous_height: usize,
    /// Where the hardware cursor actually sits, in buffer-row coordinates
    /// (upstream `hardwareCursorRow`). Diff rows are reached with relative
    /// moves computed against this.
    hardware_cursor_row: usize,
    /// Buffer row shown at the top of the viewport after the last frame
    /// (upstream `previousViewportTop`; 0 until the frame exceeds the
    /// terminal height and the main screen starts scrolling).
    previous_viewport_top: usize,
    last_render: Mutex<Instant>,
    min_frame: Duration,
    /// Last [`Terminal::drop_epoch`] this renderer observed. A change means a
    /// queued frame was dropped, so the terminal missed bytes the in-memory
    /// diff baseline assumes are on screen.
    seen_drop_epoch: u64,
    stopped: bool,
    // -- Alt-screen viewport (upstream TuiAltScreen's application-owned
    // -- scroll view; scrollback is read through a windowed render path).
    /// Scrollback rows the viewport is held above the frame end
    /// (upstream `ScrollView.scrollTop` inverted; 0 = follow the end).
    scroll_offset: usize,
    /// At the transcript end but NOT following (upstream
    /// `ScrollView.followSuppressedAtEnd`): a search reveal pinned the view
    /// with `scrollTo(end, { disableFollow: true })`, so streaming rows push
    /// the transcript past the window instead of moving it. Only meaningful
    /// while `scroll_offset == 0`; any ordinary scroll clears it.
    follow_suppressed: bool,
    /// Jump-to-earliest target (PIR-TUI-027, see
    /// [`TuiCore::set_band_top_target`]): set by `tui.altScreen.top`, cleared
    /// by any explicit scroll or once entry 0 is materialized. While set, the
    /// interactive loop re-anchors the viewport to the band top every frame so
    /// the per-frame window extension can reach the session start.
    band_top_target: bool,
    /// Transcript length at the previous render (P1-2 viewport pinning):
    /// the scrolled render path compensates `scroll_offset` by the frame's
    /// transcript growth so a viewport scrolled into history stays put
    /// while streaming appends rows (upstream alt-screen keeps an absolute
    /// `scrollTop` and disables follow instead).
    last_transcript_end: Option<usize>,
    /// Bottom dock height in rows (drives the windowed render path, which
    /// keeps the dock visible while the transcript scrolls).
    dock_height: usize,
    /// Per-frame decoration hook: the alt-screen interaction layer (search
    /// highlight, selection, scrollbar, search box, flash) applied to the
    /// painted lines before diffing.
    decorator: Option<FrameDecorator>,
    /// Whether [`Self::decorator`] can actually paint this frame (see
    /// [`FrameDecoratorPaintProbe`]). `None` = unknown/assume yes.
    decorator_paints: Option<FrameDecoratorPaintProbe>,
    /// The last frame's UNDECORATED lines (search corpus / selection source).
    last_frame: Vec<String>,
    /// Absolute buffer row painted at the top of the visible transcript area
    /// (screen-row → buffer-row mapping for mouse selection).
    last_window_start: usize,
    /// How the last frame was painted: the screen-row → buffer-row mapping
    /// the mouse family uses (transcript window + dock, see
    /// [`TuiCore::screen_row_to_buffer_row`]).
    painted_layout: PaintedLayout,
    /// Bumped on every render; search matches key off it to avoid rebuilding
    /// the corpus when the frame is unchanged.
    frame_version: u64,
    /// Inclusive row range of the last frame that differs from the previous
    /// one (`None` = byte-identical, or the whole frame on a length change).
    /// The search cache re-fingerprints only these rows instead of hashing the
    /// whole band every frame.
    last_frame_changed_rows: Option<(usize, usize)>,
    /// [`RowsWork`] of the most recent [`TuiCore::frame_lines`] (this core's
    /// canvas only): tests pin the steady-frame row-copy bytes through this
    /// per-instance copy, so parallel tests cannot pollute the measurement.
    last_rows_work: RowsWork,
    /// [`FrameWork`] of the most recent [`TuiCore::frame_lines`] (this core's
    /// build only): `rebuilt_rows`, rerendered rows and cache hits. Per-core
    /// so a frame-cache test is unaffected by parallel frames in other tests.
    last_frame_work: FrameWork,
    /// Set by [`TuiCore::invalidate_frame`]: the next full render must clear
    /// the screen (`2J` + home + `3J`) — the caller knows rows below the new
    /// content are stale (e.g. after an overlay swapped the alternate screen
    /// out), and a re-write over the existing content would duplicate the
    /// frame head on the main screen's scrollback (startup header twice for
    /// one app start).
    force_clear: bool,
    /// Set by [`TuiCore::invalidate_diff_baseline`] (writer drop): the next
    /// frame is a self-contained keyframe. It clears the visible screen
    /// (`2J` + home) so stale rows cannot survive a shrink, but unlike
    /// `force_clear` it leaves the terminal's scrollback intact — a dropped
    /// writer chunk must not erase history the user can still scroll to.
    force_screen_clear: bool,
    /// Editor cursor cell (dock-relative row, column), written by the dock
    /// component on every render (upstream `extractCursorPosition` over the
    /// editor's CURSOR_MARKER).
    dock_cursor_cell: Option<std::sync::Arc<std::sync::Mutex<Option<(usize, usize)>>>>,
    /// Upstream `clearOnShrink` (`terminal.clearOnShrink` / env
    /// `PI_CLEAR_ON_SHRINK=1`, default false): when on, a frame shorter than
    /// the tallest one painted since the last clearing full render triggers a
    /// full repaint (`2J` + `3J`) so the terminal's working area and viewport
    /// re-anchor; when off, the regular diff clears only the rows the previous
    /// frame owned (upstream `setClearOnShrink`).
    clear_on_shrink: bool,
    /// Upstream `maxLinesRendered`: the tallest frame since the last full
    /// render that cleared, i.e. the terminal's working-area high-water mark.
    /// [`TuiCore::clear_on_shrink`] compares against this, never against the
    /// previous frame length, so a frame that merely appends after a shrink
    /// does not trigger a spurious full repaint.
    max_lines_rendered: usize,
    /// PIR-TUI-027: whether the CURRENT frame carries the WHOLE transcript
    /// (`true`, the default) or only a bounded WINDOW of it (`false`, a
    /// regular-mode transcript window where entries `[0, start)` are not
    /// materialized).
    ///
    /// A clearing full render emits `2J` + home + `3J`; `3J` ERASES the
    /// terminal's scrollback, and on the main screen that scrollback is
    /// exactly the part of the transcript the user has already read. For a
    /// COMPLETE frame the rows below the clear re-emit all of it, so the
    /// erasure is repaired in the same frame (upstream's rule, kept). For a
    /// WINDOWED frame it cannot be: the re-write only carries the tail, so
    /// the clear would destroy visible history permanently (PROTOCOL v8 §5c).
    /// Every clearing repaint therefore drops the `3J` — keeps `2J` + home,
    /// which is all a repaint needs — whenever this is `false`.
    frame_is_complete_transcript: bool,
    /// Upstream `showHardwareCursor` (settings / PI_HARDWARE_CURSOR): with
    /// the cursor visible, the renderer moves it to the editor cell after
    /// every frame; hidden (default), it is hidden once and stays put.
    show_hardware_cursor: bool,
    /// Whether the terminal cursor is currently shown (tracks the emitted
    /// `?25h`/`?25l` state so repeated frames stay byte-thrifty).
    cursor_visible: bool,
    /// Windowed viewport (P0.3, huge sessions): the app owns the alternate
    /// screen and the transcript component materializes only a bounded band
    /// of blocks, so the FOLLOW path (offset 0) must paint only the visible
    /// window + dock exactly like the scrolled path does — never the whole
    /// band, and never a frame buffer proportional to the transcript.
    ///
    /// With this on, every render takes the `render_scrolled` path (the same
    /// machinery the scrolled view already uses: a full-screen window with
    /// absolute row addressing, valid because the alt screen is active), so
    /// the painted frame, the diff baseline (`previous_lines`), the cursor
    /// bookkeeping and the `FrameWork` per-row passes are all O(visible rows
    /// + dock). Off by default: the main-screen path (tuiMode regular) and
    ///   every existing test keep the byte-exact pre-windowing behavior.
    windowed_viewport: bool,
}

/// Per-frame decoration context (see [`super::altscreen_search`]).
pub type FrameDecorateContext = super::altscreen_search::FrameDecorateContext;

/// The decoration hook installed by the alt-screen interaction layer.
pub type FrameDecorator = Box<dyn Fn(&mut Vec<String>, FrameDecorateContext) + Send>;

/// Optional companion to [`FrameDecorator`]: reports whether the installed
/// decorator can paint the next frame. The production decorator is always
/// installed (a runtime `switchTuiMode` and floating overlays need it), but
/// in regular mode with no floating overlay it is a complete no-op. The core
/// uses this probe to keep the DIRTY2 fast path (`frame_scratch_raw`,
/// `last_frame_dirty`, the row budget) alive on those frames: without it a
/// no-op closure would force a full-frame scan on every regular-mode frame.
///
/// `None` means "unknown": the core then conservatively assumes the decorator
/// paints, which is the right contract for standalone test decorators that
/// mutate rows unconditionally.
pub type FrameDecoratorPaintProbe = Box<dyn Fn() -> bool + Send>;

/// How the last frame was painted, as far as the mouse family needs it: the
/// screen-row → buffer-row mapping of [`TuiCore::screen_row_to_buffer_row`].
///
/// The follow path writes the whole undecorated frame with its top row at
/// `window_start` (rows above it live in the terminal's own scrollback); the
/// scrolled path paints a transcript window (`window_start..`, `window_len`
/// rows) and the dock directly under it — a gap in buffer coordinates, since
/// the dock is always the frame's tail.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct PaintedLayout {
    /// `true` when the last frame was the windowed (scrolled) render path.
    pub windowed: bool,
    /// Absolute buffer row painted at the top of the transcript area
    /// (screen row 0).
    pub window_start: usize,
    /// Transcript rows painted (screen rows `0..window_len`).
    pub window_len: usize,
    /// Absolute buffer row one past the last transcript row (the dock start).
    pub transcript_end: usize,
    /// Dock rows painted directly below the window (screen rows
    /// `window_len..window_len + dock_len`). The dock carries the editor,
    /// footer and any open dialog/selector, so those rows are selectable.
    pub dock_len: usize,
    /// Total rows of the undecorated frame (the selection corpus length).
    pub frame_len: usize,
}

// Sub-module surfaces: the components/renderer below the facade keep their
// historical `pir_tui::core::…` paths; impl-only modules are reached through
// their types.

// Sub-module surfaces: the items below the facade keep their historical
// `pir_tui::core::…` paths through these glob re-exports.
mod box_container;
mod component;
#[allow(unused_imports)] // impl-only module: the facade declares the types
pub(crate) use component::*;
mod container;
#[allow(unused_imports)] // impl-only module: the facade declares the types
pub(crate) use container::*;
mod dirty;
mod dynamic_border;
mod instrumentation;
mod mouse;
mod rows;
mod rows_work;
pub use rows_work::*;
pub(crate) mod kitty;
pub(crate) mod scroll_math;
pub use scroll_math::*;
mod scrollbar_column;
mod spacer;
mod terminal;
mod text;
#[allow(unused_imports)] // impl-only module: the facade declares the types
pub(crate) use text::*;
mod tui_core_0;
mod tui_core_1;
mod tui_core_2;
mod tui_core_3;
mod tui_core_4;
mod writer;
#[allow(unused_imports)] // impl-only module: the facade declares the types
pub(crate) use writer::*;
