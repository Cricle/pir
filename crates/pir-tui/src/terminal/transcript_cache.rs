use super::*;

impl PayloadCache {
    /// Start a new `sync` measurement (the counters are per-sync). `epoch` is
    /// the caller's transcript content revision: equal consecutive epochs let
    /// the cache trust its per-entry revisions without re-reading them.
    pub(crate) fn begin_sync(&mut self, epoch: Option<u64>, delta: Option<EntryDelta>) {
        self.work = PayloadScanWork::default();
        if epoch != self.epoch {
            // An epoch without a delta has no per-entry version contract; do
            // not let a previous epoch's global trust survive it.
            if delta.is_none() || epoch.is_none() {
                self.trusted_epoch = None;
            }
        }
        self.epoch = epoch;
        self.delta = delta;
    }

    /// Adopt a new epoch without resetting the per-sync counters (used after
    /// an install bumped the app's revision: the entry data itself did not
    /// move).
    pub(crate) fn set_epoch(&mut self, epoch: Option<u64>) {
        if epoch != self.epoch && self.delta.is_none() {
            self.trusted_epoch = None;
        }
        self.epoch = epoch;
    }

    pub(crate) fn reset(&mut self) {
        self.len = 0;
        self.revisions.clear();
        self.bytes.clear();
        self.measured.clear();
        self.render_revisions.clear();
        self.payload_blocks.clear();
        self.render_blocks.clear();
        self.block_bytes.clear();
        self.validated.clear();
        self.render_validated.clear();
        self.delta = None;
        self.trusted_epoch = None;
        self.last_window = None;
        self.last_tail = None;
        self.range_memos.clear();
        self.render_memo = None;
        self.work = PayloadScanWork::default();
    }

    /// Grow/truncate the per-entry cache in place. Appending entries keeps the
    /// prefix's measurements (the old implementation reset all three vectors
    /// on every length change, an O(transcript) initialization per message);
    /// a prepend shifts indices and goes through [`Self::reset`] explicitly
    /// (`prepend_older_entries` / the session-reset hook).
    fn ensure_len(&mut self, len: usize) {
        if self.len == len {
            return;
        }
        let old_len = self.len;
        if len > old_len {
            self.revisions.resize(len, 0);
            self.bytes.resize(len, 0);
            self.measured.resize(len, false);
            self.render_revisions.resize(len, 0);
            self.validated.resize(len, None);
            self.render_validated.resize(len, None);
            let blocks = len.div_ceil(64);
            self.payload_blocks.resize(blocks, 0);
            self.render_blocks.resize(blocks, 0);
            self.block_bytes.resize(blocks, 0);
            self.len = len;
            // New leaves are zero until measured; refresh only the blocks
            // they landed in (the prefix keeps its summaries).
            let first = old_len / 64;
            let last = (len - 1) / 64;
            for block in first..=last {
                self.recompute_block(block);
            }
        } else {
            self.revisions.truncate(len);
            self.bytes.truncate(len);
            self.measured.truncate(len);
            self.render_revisions.truncate(len);
            self.validated.truncate(len);
            self.render_validated.truncate(len);
            self.payload_blocks.truncate(len.div_ceil(64));
            self.render_blocks.truncate(len.div_ceil(64));
            self.block_bytes.truncate(len.div_ceil(64));
            self.len = len;
            if len > 0 {
                self.recompute_block((len - 1) / 64);
            }
            // A shrink may have removed entries that a trusted delta did not
            // name; the next query revalidates conservatively.
            self.trusted_epoch = None;
        }
        self.last_window = None;
        self.last_tail = None;
        self.range_memos.clear();
        self.render_memo = None;
    }

    fn entry_leaf(index: usize, revision: u64) -> u64 {
        crate::core::mix_content_revision(revision, index as u64)
    }

    /// Rebuild one block's summaries: the payload/render revision XORs and
    /// the payload-byte sum. Every path that changes a cached `bytes[index]`
    /// ([`Self::refresh_entry`]) ends with a rebuild of the containing block —
    /// `ensure_len` for the resize edges, [`Self::recompute_blocks`] after a
    /// delta's spans, [`Self::ensure_range`] for a revalidated range — so the
    /// byte summary can never lag the leaves it sums.
    fn recompute_block(&mut self, block: usize) {
        let start = block * 64;
        let end = (start + 64).min(self.len);
        let mut payload = 0u64;
        let mut render = 0u64;
        let mut bytes = 0usize;
        for index in start..end {
            payload ^= Self::entry_leaf(index, self.revisions[index]);
            render ^= Self::entry_leaf(index, self.render_revisions[index]);
            bytes += self.bytes[index];
        }
        if block < self.payload_blocks.len() {
            self.payload_blocks[block] = payload;
            self.render_blocks[block] = render;
            self.block_bytes[block] = bytes;
        }
    }

    /// One cheap per-entry refresh: payload identity + render identity, with
    /// the recursive byte walk only when the payload identity moved. The
    /// containing block summary (revision XORs AND the payload-byte sum) is
    /// NOT recomputed here: callers refresh a whole span and then rebuild each
    /// touched block once ([`Self::apply_pending_delta`] /
    /// [`Self::ensure_range`]), because a per-entry `recompute_block` scans 64
    /// entries and turned a span refresh into O(64 × span) work (P2-2).
    fn refresh_entry(&mut self, entries: &[ChatEntry], index: usize, epoch: Option<u64>) {
        self.work.fingerprinted_entries += 1;
        let revision = entry_payload_revision(&entries[index]);
        let render_revision = entry_render_revision(&entries[index]);
        self.work.revision_scans += 1;
        if !self.measured[index] || self.revisions[index] != revision {
            let bytes = entry_payload_bytes(&entries[index]);
            self.revisions[index] = revision;
            self.bytes[index] = bytes;
            self.measured[index] = true;
            self.work.entries_measured += 1;
            self.work.payload_bytes_measured += bytes as u64;
            // The measured set moved: memoized totals and earlier range
            // fingerprints are stale.
            self.last_window = None;
            self.last_tail = None;
            self.range_memos.clear();
        }
        if self.render_validated[index] != epoch || self.render_revisions[index] != render_revision
        {
            self.render_memo = None;
        }
        self.revisions[index] = revision;
        self.render_revisions[index] = render_revision;
        self.validated[index] = epoch;
        self.render_validated[index] = epoch;
    }

    /// Refresh every entry in `[start, end)` (clamped to the entry list).
    fn refresh_entries(
        &mut self,
        entries: &[ChatEntry],
        start: usize,
        end: usize,
        epoch: Option<u64>,
    ) {
        let end = end.min(entries.len());
        let start = start.min(end);
        for index in start..end {
            self.refresh_entry(entries, index, epoch);
        }
    }

    /// Rebuild every 64-entry block summary covering `[start, end)` exactly
    /// once. `next` is a high-water mark across consecutive spans so a block
    /// shared by two spans (a boundary block, or an append span overlapping a
    /// named range) is not rebuilt twice; spans must be visited in ascending
    /// order. The summaries are rebuilt AFTER the whole delta is refreshed, so
    /// a later span's entries are already current when the shared block is
    /// folded in.
    fn recompute_blocks(&mut self, start: usize, end: usize, next: &mut usize) {
        if start >= end {
            return;
        }
        let last = (end - 1) / 64;
        for block in (start / 64).max(*next)..=last {
            self.recompute_block(block);
        }
        *next = (*next).max(last.saturating_add(1));
    }

    /// Apply the one pending [`EntryDelta`] for this epoch transition, then
    /// trust every unnamed entry's cached revisions. Only the delta's EXACT
    /// ranges are refreshed (P2-2: the old single bounding box refreshed every
    /// entry between two distant edits), and each affected block summary is
    /// rebuilt once instead of once per entry.
    fn apply_pending_delta(&mut self, entries: &[ChatEntry]) {
        self.ensure_len(entries.len());
        let Some(epoch) = self.epoch else {
            return;
        };
        let Some(delta) = self.delta.take() else {
            return;
        };
        // At most four exact ranges plus the append tail.
        const SPAN_CAP: usize = super::transcript_payload::ENTRY_DELTA_RANGE_CAP + 1;
        let mut spans = [(0usize, 0usize); SPAN_CAP];
        let mut span_count = 0usize;
        let mut note_span = |start: usize, end: usize| {
            let end = end.min(entries.len());
            let start = start.min(end);
            if start < end {
                debug_assert!(span_count < SPAN_CAP);
                spans[span_count] = (start, end);
                span_count += 1;
            }
        };
        let ranges = delta.changed_ranges();
        if ranges.is_empty() {
            // A literal-built delta names only its bounding box.
            if let Some((start, end)) = delta.changed {
                note_span(start, end);
            }
        } else {
            for &(start, end) in ranges {
                note_span(start, end);
            }
        }
        if let Some(from) = delta.appended_from {
            note_span(from, entries.len());
        }
        // Sort and merge overlapping/adjacent spans before refreshing. The
        // append tail overlaps the live entry's own `note_changed` every
        // turn; refreshing it twice would break the one-entry-change work
        // contract (and two block rebuilds for a shared boundary block).
        spans[..span_count].sort_unstable_by_key(|span| span.0);
        let mut merged = 0usize;
        for index in 0..span_count {
            let (start, end) = spans[index];
            if merged > 0 && start <= spans[merged - 1].1 {
                spans[merged - 1].1 = spans[merged - 1].1.max(end);
            } else {
                spans[merged] = (start, end);
                merged += 1;
            }
        }
        let spans = &spans[..merged];
        // Refresh every named entry first, then rebuild the block summaries:
        // two disjoint ranges can share the block at their boundary, and a
        // summary rebuilt before the second range is refreshed would be stale.
        let mut next_block = 0usize;
        for &(start, end) in spans {
            self.refresh_entries(entries, start, end, Some(epoch));
        }
        for &(start, end) in spans {
            self.recompute_blocks(start, end, &mut next_block);
        }
        self.trusted_epoch = Some(epoch);
    }

    /// Make `[start, end)`'s per-entry revisions current. With a trusted
    /// delta only never-measured entries are read; without one (direct
    /// callers) every entry whose validation is not this epoch is read.
    fn ensure_range(&mut self, entries: &[ChatEntry], start: usize, end: usize) {
        let Some(epoch) = self.epoch else {
            self.refresh_entries(entries, start, end, None);
            let mut next_block = 0usize;
            self.recompute_blocks(
                start.min(entries.len()),
                end.min(entries.len()),
                &mut next_block,
            );
            return;
        };
        let trust_unnamed = self.trusted_epoch == Some(epoch);
        // Rebuild each block summary once, after its refreshed entries. Trusted
        // entries leave their leaf untouched, so a block with no refresh needs
        // no recompute.
        let mut touched_block = None;
        for index in start..end {
            let trusted = self.validated[index] == Some(epoch)
                || (trust_unnamed && self.validated[index].is_some());
            if trusted {
                continue;
            }
            self.refresh_entry(entries, index, Some(epoch));
            let block = index / 64;
            if touched_block != Some(block) {
                if let Some(previous) = touched_block {
                    self.recompute_block(previous);
                }
                touched_block = Some(block);
            }
        }
        if let Some(block) = touched_block {
            self.recompute_block(block);
        }
    }

    /// XOR fingerprint of `[start, end)` over the block summaries. Full
    /// blocks cost one read each; only the two partial edge blocks touch
    /// per-entry values (never the entries themselves).
    fn range_hash(&self, render: bool, start: usize, end: usize) -> u64 {
        let revisions = if render {
            &self.render_revisions
        } else {
            &self.revisions
        };
        let blocks = if render {
            &self.render_blocks
        } else {
            &self.payload_blocks
        };
        let mut fingerprint = 0xcbf2_9ce4_8422_2325u64;
        fingerprint = crate::core::mix_content_revision(fingerprint, start as u64);
        fingerprint = crate::core::mix_content_revision(fingerprint, end as u64);
        let mut index = start;
        while index < end {
            if index.is_multiple_of(64) && index + 64 <= end {
                fingerprint ^= blocks[index / 64];
                index += 64;
            } else {
                fingerprint ^= Self::entry_leaf(index, revisions[index]);
                index += 1;
            }
        }
        fingerprint
    }

    /// Refresh `start..end`'s revisions and return their rolling fingerprint.
    /// A delta names the only entries that may have moved, so a content frame
    /// reads those entries; the block summaries fold the rest in O(band/64)
    /// reads with no entry access. A range already fingerprinted in this
    /// epoch is answered by the memo. `revision_scans` therefore grows by the
    /// changed-entry count (a constant for a one-entry update), not by the
    /// band length.
    fn range_fingerprint(&mut self, entries: &[ChatEntry], start: usize, end: usize) -> u64 {
        self.apply_pending_delta(entries);
        let end = end.min(entries.len());
        let start = start.min(end);
        if let Some(epoch) = self.epoch {
            if let Some(memo) =
                self.range_memos.iter().rev().find(|memo| {
                    memo.start == start && memo.end == end && memo.epoch == Some(epoch)
                })
            {
                return memo.fingerprint;
            }
        }
        self.ensure_range(entries, start, end);
        let fingerprint = self.range_hash(false, start, end);
        self.range_memos.push(RangeMemo {
            start,
            end,
            epoch: self.epoch,
            fingerprint,
        });
        if self.range_memos.len() > 8 {
            self.range_memos.remove(0);
        }
        fingerprint
    }

    /// Render identity of `[start, end)` (see [`entry_render_revision`]) from
    /// the same per-entry rolling version store. A content frame refreshes
    /// only the delta entries and folds block summaries; a settled frame
    /// reuses the memo and touches no entry.
    pub(crate) fn render_fingerprint(
        &mut self,
        entries: &[ChatEntry],
        start: usize,
        end: usize,
    ) -> u64 {
        self.apply_pending_delta(entries);
        let end = end.min(entries.len());
        let start = start.min(end);
        if let (Some(epoch), Some((cached_start, cached_end, cached_epoch, fingerprint))) =
            (self.epoch, self.render_memo)
        {
            if cached_start == start && cached_end == end && cached_epoch == Some(epoch) {
                return fingerprint;
            }
        }
        self.ensure_range(entries, start, end);
        let fingerprint = self.range_hash(true, start, end);
        if self.epoch.is_some() {
            self.render_memo = Some((start, end, self.epoch, fingerprint));
        }
        fingerprint
    }

    /// Payload bytes of `[start, end)`, memoized by range + revisions. The
    /// sum folds whole 64-entry blocks from [`Self::block_bytes`] and only the
    /// two partial edge blocks touch per-entry values, so a 512-entry band
    /// costs ~8 block reads instead of a 512-entry walk (extending a window by
    /// one 64-entry step used to re-sum the whole band: O(band²/64) over a
    /// band expansion). The value is identical to the per-entry sum.
    pub(crate) fn window_bytes(
        &mut self,
        entries: &[ChatEntry],
        start: usize,
        end: usize,
    ) -> usize {
        let end = end.min(entries.len());
        let start = start.min(end);
        let fingerprint = self.range_fingerprint(entries, start, end);
        if let Some((cached_start, cached_end, cached_fingerprint, bytes)) = self.last_window {
            if cached_start == start && cached_end == end && cached_fingerprint == fingerprint {
                return bytes;
            }
        }
        let bytes = self.range_bytes(start, end);
        self.last_window = Some((start, end, fingerprint, bytes));
        bytes
    }

    /// Exact sum of `bytes[start..end)` from the block summaries: one read per
    /// full block, per-entry reads only in the two partial edge blocks. Callers
    /// must have made the range current first (block summaries are maintained
    /// by [`Self::recompute_block`]; every refresh path rebuilds the blocks it
    /// touched).
    fn range_bytes(&self, start: usize, end: usize) -> usize {
        let mut bytes = 0usize;
        let mut index = start;
        while index < end {
            if index.is_multiple_of(64) && end - index >= 64 {
                bytes += self.block_bytes[index / 64];
                index += 64;
            } else {
                bytes += self.bytes[index];
                index += 1;
            }
        }
        bytes
    }

    /// [`tail_window_start`] over the cached per-entry bytes: the same
    /// backward walk and the same result, but consumed 64-entry blocks are
    /// skipped with one [`Self::block_bytes`] read each, so a band scan costs
    /// O(64 + band/64) instead of one read per entry (a 512-entry tail band
    /// was 512 reads per replan). An unchanged tail range returns the memoized
    /// start without the walk and without a per-entry fingerprint scan.
    ///
    /// The block skip is exact, not an estimate: every cached byte count is
    /// non-negative, so if the whole block fits the remaining budget the
    /// original entry-by-entry walk would have consumed every entry of it; a
    /// block that does not fit (or whose remainder crosses the `max_entries`
    /// floor) falls through to the per-entry walk, which reproduces the
    /// original stop — including the newest entry that alone exceeds the
    /// budget (kept as a one-entry window) and the exact-fit boundary
    /// (`== budget` still fits).
    pub(crate) fn tail_start(
        &mut self,
        entries: &[ChatEntry],
        max_entries: usize,
        budget: usize,
    ) -> usize {
        let total = entries.len();
        if total == 0 {
            return 0;
        }
        let max_entries = max_entries.max(1);
        let from = total.saturating_sub(max_entries);
        let fingerprint = self.range_fingerprint(entries, from, total);
        if let Some((cached_len, cached_max, cached_budget, cached_fingerprint, start)) =
            self.last_tail
        {
            if cached_len == total
                && cached_max == max_entries
                && cached_budget == budget
                && cached_fingerprint == fingerprint
            {
                return start;
            }
        }
        let mut start = total;
        let mut bytes = 0usize;
        let mut count = 0usize;
        while start > from && count < max_entries {
            // Whole-block skip. Only a block fully inside `[from, start)` may
            // be taken at once, and only when the entry allowance covers all
            // 64 of its entries and the block sum fits the remaining budget.
            if start.is_multiple_of(64) {
                let block = start / 64 - 1;
                let block_start = block * 64;
                if block_start >= from && max_entries - count >= 64 {
                    let block_bytes = self.block_bytes[block];
                    if bytes.saturating_add(block_bytes) <= budget {
                        start -= 64;
                        bytes += block_bytes;
                        count += 64;
                        continue;
                    }
                }
            }
            let entry_bytes = self.bytes[start - 1];
            if bytes.saturating_add(entry_bytes) > budget {
                if count == 0 {
                    start -= 1;
                }
                break;
            }
            start -= 1;
            bytes += entry_bytes;
            count += 1;
        }
        self.last_tail = Some((total, max_entries, budget, fingerprint, start));
        start
    }
}

/// Test/probe seams for the block-summed window planning.
///
/// [`PayloadCache::window_bytes`] / [`PayloadCache::tail_start`] are
/// crate-private and normally driven through [`TranscriptWindow::sync`] under
/// the fixed transcript budgets. These forward to them with an explicit
/// range/budget and the conservative (no-delta, no-epoch) revalidation, so the
/// equivalence tests can compare every accelerated query against the
/// brute-force per-entry walk ([`window_payload_bytes`] /
/// [`tail_window_start`]) — including entry-list growth/shrink and in-place
/// mutation, where a stale block summary would show up immediately.
impl TranscriptWindow {
    /// [`PayloadCache::window_bytes`] for `[start, end)`.
    #[doc(hidden)]
    pub fn payload_window_bytes(
        &mut self,
        entries: &[ChatEntry],
        start: usize,
        end: usize,
    ) -> usize {
        self.payload.begin_sync(None, None);
        self.payload.window_bytes(entries, start, end)
    }

    /// [`PayloadCache::tail_start`] for an explicit `(max_entries, budget)`.
    #[doc(hidden)]
    pub fn payload_tail_start(
        &mut self,
        entries: &[ChatEntry],
        max_entries: usize,
        budget: usize,
    ) -> usize {
        self.payload.begin_sync(None, None);
        self.payload.tail_start(entries, max_entries, budget)
    }
}

/// The tail window's start under the tail budget: scan back from the end
/// until the byte budget binds. The budget ALWAYS binds; `_min_entries` is
/// retained for callers' intent and API stability but cannot force an
/// over-budget window. The newest entry is always kept, even when it alone
/// exceeds the budget: a window with nothing to paint is worse than one
/// oversized block, and the single block is the one thing the window cannot
/// split. Pure; the scan is bounded by `max_entries`.
pub fn tail_window_start(
    entries: &[ChatEntry],
    _min_entries: usize,
    max_entries: usize,
    budget: usize,
) -> usize {
    let mut start = entries.len();
    let mut bytes = 0usize;
    let mut count = 0usize;
    while start > 0 && count < max_entries {
        let entry_bytes = entry_payload_bytes(&entries[start - 1]);
        if bytes.saturating_add(entry_bytes) > budget {
            if count == 0 {
                // Winnow everything except the newest entry: the window is
                // empty only for an empty transcript.
                start -= 1;
            }
            break;
        }
        start -= 1;
        bytes += entry_bytes;
        count += 1;
    }
    start
}

/// The first entry regular mode (main screen, native scrollback) materializes.
///
/// Ordinary transcripts keep the pre-P0.3 whole-transcript shape: everything
/// at or below [`TRANSCRIPT_WINDOW_MAX_ENTRIES`] is materialized. Above that
/// cap a 100k-entry session would build every block and every cached row on
/// the main screen, so the materialized set becomes a bounded tail. `current`
/// is the previous start; it is kept until the computed tail has drifted a
/// full window, so a regular session repaints its frame once per window
/// instead of once per message.
pub fn regular_window_start(entries: &[ChatEntry], current: usize) -> usize {
    if entries.len() <= TRANSCRIPT_WINDOW_MAX_ENTRIES {
        return 0;
    }
    let current = current.min(entries.len().saturating_sub(1));
    let exact = tail_window_start(
        entries,
        0,
        TRANSCRIPT_WINDOW_MAX_ENTRIES,
        TRANSCRIPT_WINDOW_MAX_BYTES,
    );
    if exact < current || exact.saturating_sub(current) >= TRANSCRIPT_WINDOW_MAX_ENTRIES {
        exact
    } else {
        current
    }
}

/// Whole-band average rows per entry (rounded up, always >= 1) for
/// [`advance_window`]'s release estimate.
///
/// Rounded UP on purpose: the release computes `drop = gap / rows_per_entry`,
/// so a floored fractional average over-drops. Measured on a 454-row /
/// 234-entry band of ~2-row entries (a session of 48 KB tool results), the
/// floor gave 1 row/entry and the release dropped 148 entries (~296 rows) for
/// a 174-row gap — the frame shrank under the viewport and
/// `TuiCore::render_scrolled` clamped the offset (the viewport jumped). With
/// the average rounded up the uniform case releases exactly the gap.
///
/// `band_rows` is the painted frame length (transcript rows + dock) and
/// `count` the materialized window's entry count.
pub fn band_rows_per_entry(band_rows: usize, count: usize) -> usize {
    band_rows.div_ceil(count.max(1)).max(1)
}

/// One on-demand window step for a SCROLLED view (pure; see the module note):
/// extend-ahead while the view is close to the materialized top, release the
/// rows the view has scrolled well past when the window is over the byte cap.
///
/// `visible_top` is the frame row at the top of the painted window (band
/// space, `TuiCore::visible_top`), `viewport_rows` the transcript viewport
/// height and `rows_per_entry` the observed band rows per window entry (>=1).
///
/// The release is an ESTIMATE, not a row bound: `drop = gap / rows_per_entry`
/// treats the band as uniform, and the band exposes only its TOTAL row count,
/// so the step cannot bound the drop by the actual rows of the entries it
/// releases. In a mixed-height band (one huge block and many tiny ones) the
/// released rows can exceed `gap` — even `visible_top` — and the frame shrinks
/// below `scroll_offset + viewport_rows`, which makes
/// `TuiCore::render_scrolled` clamp the offset toward the end: the viewport
/// jumps and on-screen rows are lost. The two-viewport margin only keeps the
/// estimate conservative for a uniform-height band; it is not a guarantee.
/// The step is capped at [`TRANSCRIPT_WINDOW_STEP_ENTRIES`] entries so one
/// frame re-lays-out a bounded slice (a mixed band converges over the next
/// scrolled frames instead of dropping its whole top at once). The tail
/// window and the return-to-live-end collapse still bound the band by the
/// budgets above.
pub fn advance_window(
    start: usize,
    total: usize,
    window_bytes: usize,
    visible_top: usize,
    viewport_rows: usize,
    rows_per_entry: usize,
    scrolled: bool,
) -> usize {
    let max_start = total.saturating_sub(1);
    // Extend-ahead: the view approaches the materialized top while scrolling
    // up -> pull the next older chunk in. Gated on an actual scroll: a view
    // merely pinned at the end (search reveal) must not materialize.
    let ahead = viewport_rows.saturating_mul(2);
    if scrolled && start > 0 && visible_top <= ahead && window_bytes <= TRANSCRIPT_WINDOW_MAX_BYTES
    {
        return start
            .saturating_sub(TRANSCRIPT_WINDOW_STEP_ENTRIES)
            .min(max_start);
    }
    // Release: over the byte cap with more than two viewports of rows between
    // the window top and the view -> drop an ESTIMATED `gap / rows_per_entry`
    // entries (the LRU side), capped at one window step per frame.
    // `rows_per_entry` is the whole-band average (callers round UP), so the
    // estimate is exact only for a uniform-height band: when the entries near
    // the top are taller than the average, `drop * rows_per_entry` can exceed
    // `gap` (even `visible_top`) and `TuiCore::render_scrolled` clamps the
    // offset toward the end — the viewport jumps. The per-step cap bounds how
    // many entries (and therefore rows) one frame may release, so a
    // mixed-height band re-lays-out a bounded slice per scrolled frame and
    // converges over the next frames; the two-viewport margin is still not a
    // hard guarantee for such bands (see the function docs).
    if window_bytes > TRANSCRIPT_WINDOW_MAX_BYTES && visible_top > viewport_rows.saturating_mul(2) {
        let gap = visible_top - viewport_rows.saturating_mul(2);
        let drop = (gap / rows_per_entry.max(1)).clamp(1, TRANSCRIPT_WINDOW_STEP_ENTRIES);
        return (start + drop).min(max_start);
    }
    start
}

/// Whether the scrolled view has reached the materialized top of a PAGED
/// session and should stream the next older chunk off disk (the "load more"
/// trigger; pure, regression-tested).
///
/// Fires only while the viewport is windowed AND scrolled (`scroll_offset > 0`:
/// a follow view never pages backward), the materialized window starts at entry
/// 0 (everything resident is materialized), the view is within one viewport of
/// the band top, the session offers a cursor, and no request is in flight or
/// failing. Re-evaluated every frame, so once a loaded chunk is consumed down to
/// `window_start == 0` again the NEXT chunk is requested automatically.
pub fn should_load_older(
    windowed: bool,
    scrolled: bool,
    window_start: usize,
    visible_top: usize,
    viewport_rows: usize,
    cursor_available: bool,
    request_in_flight: bool,
) -> bool {
    if !windowed || !scrolled || request_in_flight || !cursor_available {
        return false;
    }
    window_start == 0 && visible_top <= viewport_rows.saturating_mul(2).max(1)
}
