use super::*;

impl TuiCore {
    pub fn new(terminal: Terminal) -> Self {
        let terminal = Arc::new(terminal);
        let sink_terminal = Arc::clone(&terminal);
        let program_status_reporter = Mutex::new(ProgramStatusReporter::new(
            Arc::new(move |status: &ProgramStatus| sink_terminal.set_program_status(status)),
            Arc::new(|| -> Option<String> { None }),
        ));
        Self {
            terminal,
            program_status_reporter,
            content: Mutex::new(Vec::new()),
            previous_lines: Vec::new(),
            frame_scratch: Vec::new(),
            frame_slots: Vec::new(),
            frame_scratch_raw: true,
            last_frame_dirty: None,
            pending_dirty: DirtyRanges::new(),
            deferred_blocks: Vec::new(),
            pending_forced_blocks: Vec::new(),
            dirty_range_cap: 2048,
            frame_row_budget: 0,
            scrolled_scratch: Vec::new(),
            previous_width: 0,
            previous_height: 0,
            hardware_cursor_row: 0,
            previous_viewport_top: 0,
            last_render: Mutex::new(Instant::now() - Duration::from_secs(1)),
            min_frame: Duration::from_millis(16),
            seen_drop_epoch: 0,
            stopped: false,
            scroll_offset: 0,
            follow_suppressed: false,
            band_top_target: false,
            last_transcript_end: None,
            dock_height: 0,
            decorator: None,
            decorator_paints: None,
            last_frame: Vec::new(),
            last_window_start: 0,
            painted_layout: PaintedLayout::default(),
            frame_version: 0,
            last_frame_changed_rows: None,
            last_rows_work: RowsWork::default(),
            last_frame_work: FrameWork::default(),
            force_clear: false,
            force_screen_clear: false,
            dock_cursor_cell: None,
            clear_on_shrink: false,
            max_lines_rendered: 0,
            frame_is_complete_transcript: true,
            show_hardware_cursor: false,
            cursor_visible: true,
            windowed_viewport: false,
        }
    }

    pub fn terminal(&self) -> &Terminal {
        &self.terminal
    }

    /// Set the terminal title without the render lock (`&self`; extension
    /// `ctx.ui.setTitle` notifications land here from the drain loop).
    pub fn set_title(&self, title: &str) {
        self.terminal.set_title(title);
    }

    /// Current terminal columns without the render lock (`&self`; renderer
    /// option payloads read the width from the drain loop).
    pub fn columns(&self) -> usize {
        self.terminal.columns()
    }

    /// Current terminal rows without the render lock (`&self`; the alt-screen
    /// scroll geometry reads the height the same way it reads the width).
    pub fn rows(&self) -> usize {
        self.terminal.rows()
    }

    /// Report what the program is doing (OSC 7501) without any other lock
    /// (`&self`; mirrors [`TuiCore::set_title`]).
    pub fn set_program_status(&self, status: &ProgramStatus) {
        self.terminal.set_program_status(status);
    }

    /// The OSC 7501 program-status reporter (upstream
    /// `interactive-mode.programStatus`). The agent event loop drives the
    /// upstream transitions through it: `agent_start` when a run begins,
    /// `assistant_message_end` for each assistant response, `compaction_start`
    /// / `compaction_end` around compaction, `agent_settled` when the run
    /// settles, `set_blocked` while a dialog waits for the user, and `reset`
    /// after a session switch.
    pub fn program_status_reporter(&self) -> std::sync::MutexGuard<'_, ProgramStatusReporter> {
        self.program_status_reporter
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    pub fn push_content(&mut self, component: Box<dyn Component>) {
        self.content
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .push(component);
    }

    // -----------------------------------------------------------------------
    // Alt-screen viewport: scrollback + interaction-layer hooks.
    // -----------------------------------------------------------------------

    /// Scroll the viewport `offset` rows above the frame end (upstream
    /// fullscreen `ScrollView` scrollback; 0 restores follow-end). Returning
    /// to 0 drops the windowed cache so the next render full-repaints.
    ///
    /// This is upstream `ScrollView.scrollTo(top)` / `scrollBy(n)` without
    /// `disableFollow`: the view follows again at the end, so a pending
    /// search pin ([`TuiCore::scroll_to`] with `disable_follow`) is cleared —
    /// including when the offset does not move (upstream `scrollBy` at the
    /// suppressed end re-enables follow with `moved === 0`).
    pub fn set_scroll_offset(&mut self, offset: usize) {
        self.scroll_to(offset, false);
    }

    /// Re-anchor the viewport to the materialized band's top WITHOUT clearing
    /// the jump-to-earliest target (PIR-TUI-027). The interactive loop calls
    /// this every frame while [`TuiCore::band_top_target`] is set; unlike
    /// [`TuiCore::set_scroll_offset`] it is not a user scroll, so the target
    /// survives until entry 0 is materialized or the user scrolls again.
    pub fn anchor_to_band_top(&mut self, offset: usize) {
        if offset == 0 && self.scroll_offset > 0 {
            self.invalidate_frame();
            self.last_transcript_end = Some(self.last_frame_transcript_end());
        }
        self.scroll_offset = offset;
        self.follow_suppressed = false;
    }

    /// Upstream `ScrollView.scrollTo(top, { disableFollow })` in the
    /// viewport's inverted coordinates: move to `offset` rows above the frame
    /// end and, with `disable_follow` and an offset that lands on the end
    /// (`offset == 0`), hold the view there *without* following (upstream
    /// `followSuppressedAtEnd`) — the search reveal uses this so streaming
    /// rows grow below the window instead of pushing it. Any later scroll
    /// toward the end ([`TuiCore::set_scroll_offset`], the wheel/keys) or
    /// `scrollToEnd` clears the pin.
    pub fn scroll_to(&mut self, offset: usize, disable_follow: bool) {
        // A concrete scroll target supersedes the jump-to-earliest pin
        // (PIR-TUI-027): the loop re-anchors only while the pin is set.
        if !(offset == 0 && self.band_top_target && self.scroll_offset == 0) {
            self.band_top_target = false;
        }
        if offset == 0 && self.scroll_offset > 0 {
            self.invalidate_frame();
            // Leaving the windowed path: the pinning baseline becomes the end
            // the view is held at (the last rendered frame's transcript end),
            // so a search reveal that lands on the end keeps pinning the rows
            // that followed it instead of starting from no baseline.
            self.last_transcript_end = Some(self.last_frame_transcript_end());
        }
        self.scroll_offset = offset;
        self.follow_suppressed = disable_follow && offset == 0;
    }

    /// Set the jump-to-earliest target (PIR-TUI-027): while it is set, the
    /// interactive loop re-anchors the scrolled viewport to the materialized
    /// band's top every frame, so the on-demand window extension (one chunk
    /// per frame, `TRANSCRIPT_WINDOW_STEP_ENTRIES`) can walk all the way to
    /// entry 0 instead of stopping after a single chunk.
    ///
    /// `tui.altScreen.top` (Ctrl+Home) sets it; any explicit scroll through
    /// [`TuiCore::scroll_to`] clears it, as does materializing entry 0 (there
    /// is nothing above the band left to chase).
    pub fn set_band_top_target(&mut self, on: bool) {
        self.band_top_target = on;
    }

    /// Whether the jump-to-earliest target is set (test/diagnostic seam).
    pub fn band_top_target(&self) -> bool {
        self.band_top_target
    }

    /// Clear the target once the whole transcript is materialized — the loop
    /// calls this from the band sync when `window.start() == 0`.
    pub fn clear_band_top_target(&mut self) {
        self.band_top_target = false;
    }

    /// The transcript end of the last rendered frame (undocked), for the
    /// viewport paths that re-anchor between renders.
    fn last_frame_transcript_end(&self) -> usize {
        crate::core::scroll_math::viewport_geometry(
            self.last_frame.len(),
            self.dock_height,
            self.terminal.rows().max(1),
        )
        .transcript_end
    }

    /// Whether the viewport tracks new transcript rows (upstream
    /// `ScrollView.isFollowingEnd`): at the end and not search-pinned.
    pub fn is_following(&self) -> bool {
        self.scroll_offset == 0 && !self.follow_suppressed
    }

    /// Whether the view is held at the transcript end by a search reveal
    /// (upstream `ScrollView.followSuppressedAtEnd`).
    pub fn follow_suppressed(&self) -> bool {
        self.follow_suppressed
    }

    /// The current scrollback offset in rows (0 = follow the end).
    pub fn scroll_offset(&self) -> usize {
        self.scroll_offset
    }

    /// Upstream `ScrollView.updateLayout` for the fullscreen viewport, run
    /// once per frame from [`TuiCore::render`] before the render path is
    /// chosen: a following viewport re-anchors at the transcript end, while a
    /// non-following one (scrolled into history, or held at the end by a
    /// search reveal) keeps its absolute window and absorbs the transcript's
    /// growth ([`pinned_scroll_offset`]). Landing back at the end resumes
    /// follow unless the search pin holds it.
    pub(crate) fn update_viewport_layout(&mut self, transcript_end: usize, max: usize) {
        if self.is_following() {
            self.last_transcript_end = Some(transcript_end);
            self.scroll_offset = 0;
            return;
        }
        self.scroll_offset = pinned_scroll_offset(
            self.scroll_offset,
            self.last_transcript_end,
            transcript_end,
            max,
        );
        self.last_transcript_end = Some(transcript_end);
        // Leaving the end drops the search pin (upstream `updateLayout`).
        if self.scroll_offset > 0 {
            self.follow_suppressed = false;
        }
    }

    /// Bottom dock height in rows (see [`TuiCore::set_dock_height`]).
    pub fn dock_height(&self) -> usize {
        self.dock_height
    }

    /// Enable/disable the windowed viewport (see the field docs). The
    /// caller (the interactive loop) turns it on exactly when the app owns
    /// the alternate screen: with the alt screen active the frame IS the
    /// screen, so the follow path may paint a window of the materialized
    /// transcript instead of the whole frame.
    pub fn set_windowed_viewport(&mut self, on: bool) {
        self.windowed_viewport = on;
    }

    /// Whether the windowed viewport is on.
    pub fn windowed_viewport(&self) -> bool {
        self.windowed_viewport
    }

    /// Declare whether the frames about to be rendered carry the WHOLE
    /// transcript (see [`TuiCore::frame_is_complete_transcript`]). The
    /// regular-mode caller sets it to `start == 0` before every render: a
    /// non-zero transcript-window start means the frame is a bounded tail, and
    /// a `3J` clear would then erase scrollback the frame cannot re-emit.
    pub fn set_frame_is_complete_transcript(&mut self, complete: bool) {
        self.frame_is_complete_transcript = complete;
    }

    /// Whether the current frame carries the whole transcript.
    pub fn frame_is_complete_transcript(&self) -> bool {
        self.frame_is_complete_transcript
    }

    /// Re-anchor the scroll-pinning baseline after the caller changed the
    /// materialized transcript window (P0.3): the frame's row count changed
    /// at the TOP (blocks materialized/released), and unlike a live append
    /// that must NOT move the view, the offset-from-the-end is invariant
    /// under such a change. Clearing the baseline makes the next
    /// [`TuiCore::render`] trust the caller's [`TuiCore::set_scroll_offset`]
    /// instead of compensating against the previous frame's length.
    pub fn resync_window(&mut self) {
        self.last_transcript_end = None;
    }

    /// Report the dock's height so the windowed scroll path can keep the
    /// editor/footer visible while the transcript scrolls (set every frame
    /// from the event loop).
    pub fn set_dock_height(&mut self, height: usize) {
        self.dock_height = height;
    }

    /// Install the shared editor-cursor cell (written by the dock component
    /// during each frame's component render).
    pub fn set_dock_cursor_cell(
        &mut self,
        cell: std::sync::Arc<std::sync::Mutex<Option<(usize, usize)>>>,
    ) {
        self.dock_cursor_cell = Some(cell);
    }

    /// `showHardwareCursor` (settings / `PI_HARDWARE_CURSOR=1`): when true
    /// the terminal cursor is moved to the editor cell after every frame
    /// (IME candidate positioning, upstream `positionHardwareCursor`); when
    /// false (default) it is hidden and the editor's reverse-video cell is
    /// the visible cursor.
    pub fn set_show_hardware_cursor(&mut self, show: bool) {
        self.show_hardware_cursor = show;
    }

    /// `terminal.clearOnShrink` (settings / `PI_CLEAR_ON_SHRINK=1`, default
    /// false): upstream `setClearOnShrink`. With it on, a frame shorter than
    /// the tallest painted since the last clearing full render takes the full
    /// repaint path (`2J` + `3J`) instead of the diff; with it off (default)
    /// the diff's own tail cleanup keeps the existing behavior and the working
    /// area stays at its high-water mark.
    pub fn set_clear_on_shrink(&mut self, enabled: bool) {
        self.clear_on_shrink = enabled;
    }

    /// The current `clearOnShrink` cell (test/diagnostic seam).
    pub fn clear_on_shrink(&self) -> bool {
        self.clear_on_shrink
    }

    /// Upstream `maxLinesRendered` high-water mark (test/diagnostic seam).
    pub fn max_lines_rendered(&self) -> usize {
        self.max_lines_rendered
    }

    /// Whether the terminal cursor is currently shown.
    pub fn cursor_visible(&self) -> bool {
        self.cursor_visible
    }

    /// Install the per-frame decoration hook (search highlight, selection,
    /// scrollbar, flash — see [`crate::altscreen_search`]).
    pub fn set_decorator(&mut self, decorator: Option<FrameDecorator>) {
        self.decorator = decorator;
    }

    /// Install (or clear) the paint probe that tells the core whether the
    /// decorator can actually rewrite rows on a frame. See
    /// [`FrameDecoratorPaintProbe`].
    pub fn set_decorator_paint_probe(&mut self, probe: Option<FrameDecoratorPaintProbe>) {
        self.decorator_paints = probe;
    }

    /// Whether the decorator can paint the next frame. No decorator, or a
    /// probe that says it is idle, keeps the raw-frame fast path valid.
    pub(crate) fn decorator_may_paint(&self) -> bool {
        self.decorator.is_some() && self.decorator_paints.as_ref().is_none_or(|probe| probe())
    }

    /// The last frame's undecorated lines (search corpus / selection source).
    /// Borrowed: callers must not hold it across a `&mut TuiCore` call.
    pub fn last_frame_lines(&self) -> &[String] {
        &self.last_frame
    }

    /// The lines actually painted last frame (post-decoration), one per
    /// terminal row — the transcript dump for `fullscreenExitOutput=transcript`.
    pub fn last_screen_lines(&self) -> Vec<String> {
        self.previous_lines.clone()
    }

    /// Absolute buffer row painted at the top of the visible transcript area
    /// (screen-row → buffer-row mapping for mouse selection).
    pub fn visible_top(&self) -> usize {
        self.last_window_start
    }

    /// How the last frame was painted (see [`PaintedLayout`]).
    pub fn painted_layout(&self) -> PaintedLayout {
        self.painted_layout
    }

    /// [`RowsWork`] of the last [`TuiCore::render`]'s component canvas: rows
    /// claimed, bytes copied from component caches, and bytes served by the
    /// exact-content reuse path. This core's own measurement — safe to read in
    /// a parallel test binary (unlike the process-wide
    /// [`RowsWork::snapshot`]).
    pub fn last_frame_rows_work(&self) -> RowsWork {
        self.last_rows_work
    }

    /// [`FrameWork`] of the last [`TuiCore::render`]'s component build (this
    /// core's own measurement; the process-wide counters include concurrent
    /// tests). `rebuilt_rows`/`rerendered_rows` count rows whose component
    /// re-ran `render_into`; `cached_rows` counts rows the revision cache
    /// served without a render.
    pub fn last_frame_work(&self) -> FrameWork {
        self.last_frame_work
    }

    // -----------------------------------------------------------------------
    // DIRTY2: dirty block/row intervals
    // -----------------------------------------------------------------------

    /// Dirty marks accumulated since the last render (block id + merged row
    /// intervals). Empty once a frame has consumed them; a frame that hit its
    /// row budget leaves the deferred subset here for the next frame.
    #[doc(hidden)]
    pub fn pending_dirty(&self) -> &DirtyRanges {
        &self.pending_dirty
    }

    /// Distinct dirty rows waiting for the next frame.
    #[doc(hidden)]
    pub fn pending_dirty_rows(&self) -> usize {
        self.pending_dirty.rows()
            + self
                .deferred_blocks
                .iter()
                .map(|id| {
                    let (component, block) = unpack_block_id(*id);
                    self.block_row_range(component, block)
                        .map_or(0, |(start, end)| end - start)
                })
                .sum::<usize>()
    }

    /// Number of coalesced dirty intervals waiting for the next frame.
    #[doc(hidden)]
    pub fn pending_dirty_ranges(&self) -> usize {
        self.pending_dirty.len() + self.deferred_blocks.len()
    }

    /// Coalescing insertions accumulated in the pending set.
    #[doc(hidden)]
    pub fn pending_dirty_merges(&self) -> u64 {
        self.pending_dirty.merges()
    }

    /// Whether the next frame has dirty work that was not painted yet (the
    /// event loop must keep its dirty flag set / schedule the next deadline).
    #[doc(hidden)]
    pub fn has_pending_dirty(&self) -> bool {
        !self.pending_dirty.is_empty() || !self.deferred_blocks.is_empty()
    }

    /// Discard all pending dirty/deferred/forced frame work. Called when the
    /// renderer drops its cached frame slots or resets the transcript: those
    /// ids name blocks/rows of a frame that no longer exists, and stale ids
    /// would keep [`TuiCore::has_pending_dirty`] true forever (idle repaint
    /// loop).
    pub(crate) fn clear_pending_frame_work(&mut self) {
        self.pending_dirty = DirtyRanges::new();
        self.deferred_blocks.clear();
        self.pending_forced_blocks.clear();
    }

    /// Drain a producer [`DirtyInbox`] into this core's pending set. Call once
    /// per loop pass before the frame decision; the O(pending blocks) drain
    /// happens on the UI thread, while the producer's `note_block` calls never
    /// wait for a render. Overflow (more distinct blocks than the inbox bound,
    /// or an explicit `note_full`) becomes one whole-frame dirty marker.
    #[doc(hidden)]
    pub fn absorb_dirty_inbox(&mut self, inbox: &DirtyInbox) {
        let batch = inbox.drain();
        if batch.overflow {
            let rows = self.last_frame.len().max(self.frame_scratch.len()).max(1);
            self.mark_dirty_rows(u64::MAX, 0, rows);
            return;
        }
        for (block, _revision) in batch.blocks {
            let (component, block_index) = unpack_block_id(block);
            let Some((start, end)) = self.block_row_range(component, block_index) else {
                continue;
            };
            self.mark_dirty_rows(block, start, end);
            if !self.pending_forced_blocks.contains(&block) {
                self.pending_forced_blocks.push(block);
            }
        }
    }

    /// Mark an absolute frame row range dirty for the next frame. Multiple
    /// marks for the same block in one frame are latest-wins at the block
    /// level (the interval is the union; no per-delta queue grows).
    #[doc(hidden)]
    pub fn mark_dirty_rows(&mut self, block: u64, start: usize, end: usize) {
        if self.pending_dirty.len() + self.deferred_blocks.len() >= self.dirty_range_cap {
            // Bounded queue: collapse a pathological burst to one full-frame
            // marker instead of letting the interval vector grow with the
            // producer's event rate.
            let rows = self.last_frame.len().max(self.frame_scratch.len()).max(1);
            self.pending_dirty.mark_full(rows);
            self.deferred_blocks.clear();
            self.pending_forced_blocks.clear();
            return;
        }
        self.pending_dirty.mark(block, start, end);
    }

    /// Mark one block of the last frame dirty by id. The row range is resolved
    /// from the frame block cache (`None` when the block did not exist in the
    /// last frame). The block is also forced through `render_block_into` on
    /// the next frame even if its content revision did not move — useful for
    /// app-layer in-place edits that repaint bytes without publishing a new
    /// revision.
    #[doc(hidden)]
    pub fn mark_dirty_block(&mut self, component: usize, block: usize) -> Option<(usize, usize)> {
        let id = pack_block_id(component, block);
        let (start, end) = self.block_row_range(component, block)?;
        self.mark_dirty_rows(id, start, end);
        if !self.pending_forced_blocks.contains(&id) {
            self.pending_forced_blocks.push(id);
        }
        Some((start, end))
    }

    /// Row range of one cached block in the last frame, if it exists.
    #[doc(hidden)]
    pub fn block_row_range(&self, component: usize, block: usize) -> Option<(usize, usize)> {
        let slot = self.frame_slots.get(component)?;
        if slot.blocks.is_empty() {
            return (block == 0).then(|| (slot.start, slot.start + slot.rows.len()));
        }
        let block = slot.blocks.get(block)?;
        Some((block.start, block.start + block.rows.len()))
    }

    /// Bound the rows one frame may assemble (0 = unlimited). Deferred blocks
    /// keep their previous cached rows and stale revision; their dirty range
    /// stays in [`TuiCore::pending_dirty`] for the next frame.
    #[doc(hidden)]
    pub fn set_frame_row_budget(&mut self, rows: usize) {
        self.frame_row_budget = rows;
    }

    #[doc(hidden)]
    pub fn frame_row_budget(&self) -> usize {
        self.frame_row_budget
    }

    /// `requestRender` with the TUI-P1 input-priority escape hatch: a key,
    /// paste or mouse event bypasses the 16 ms clamp, a background dirtiness
    /// signal coalesces to the next frame deadline.
    #[doc(hidden)]
    pub fn request_render_with_priority(&mut self, input_priority: bool) -> bool {
        if self.frame_due_at(Instant::now(), input_priority) {
            self.render();
            true
        } else {
            false
        }
    }

    /// Map a screen row (0-based from the top of the terminal) to the absolute
    /// buffer row whose undecorated line is shown there; `None` for a row
    /// below the painted content (a frame shorter than the screen).
    ///
    /// This is the mouse family's screen → buffer mapping: the transcript
    /// rows resolve through the painted window and the dock rows (editor,
    /// footer, dialogs) resolve through [`PaintedLayout::transcript_end`], so
    /// a drag that reaches "the content below the transcript" selects exactly
    /// the lines on screen and [`last_frame_lines`](Self::last_frame_lines)
    /// holds their text.
    pub fn screen_row_to_buffer_row(&self, screen_row: usize) -> Option<usize> {
        let layout = self.painted_layout;
        if layout.frame_len == 0 {
            return None;
        }
        if screen_row < layout.window_len {
            let row = layout.window_start + screen_row;
            return if row < layout.frame_len {
                Some(row)
            } else {
                None
            };
        }
        let dock_row = screen_row - layout.window_len;
        if dock_row >= layout.dock_len {
            return None;
        }
        let row = layout.transcript_end + dock_row;
        if row < layout.frame_len {
            Some(row)
        } else {
            None
        }
    }

    /// Rows of the last undecorated frame (0 before the first render).
    pub fn frame_buffer_length(&self) -> usize {
        self.last_frame.len()
    }

    /// Monotonic frame counter; the search layer keys its match cache on it.
    pub fn frame_version(&self) -> u64 {
        self.frame_version
    }

    /// Inclusive row range of the last frame whose raw content changed since
    /// the previous render. `None` = the frames were byte-identical (after a
    /// frame-length change the whole frame is reported). The search cache uses
    /// this to avoid fingerprinting the whole band on every frame.
    pub fn last_frame_changed_rows(&self) -> Option<(usize, usize)> {
        self.last_frame_changed_rows
    }

    /// Test/benchmark seam: `(rows, bytes)` of the last undecorated frame.
    /// `bytes` is the sum of the row payloads (ANSI included), the frame's
    /// resident size proxy; a 100k-line transcript test pins the bounded
    /// window's frame against it.
    pub fn last_frame_stats(&self) -> (usize, usize) {
        (
            self.last_frame.len(),
            self.last_frame.iter().map(String::len).sum(),
        )
    }

    /// Apply the decoration hook to `lines` (no-op when none installed).
    /// Returns whether the decorator may have painted the rows; callers clear
    /// [`Self::frame_scratch_raw`] only when that is true.
    pub(crate) fn apply_decorator(
        &mut self,
        lines: &mut Vec<String>,
        context: FrameDecorateContext,
    ) -> bool {
        let paints = self.decorator_may_paint();
        if let Some(decorator) = &self.decorator {
            decorator(lines, context);
        }
        paints
    }
}
