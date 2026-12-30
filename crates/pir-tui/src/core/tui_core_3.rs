use super::*;

impl TuiCore {
    /// Render one frame with upstream diff rules (pi-tui
    /// `tui-main-screen.ts` doRender). The frame lives on the main screen:
    /// once it is taller than the terminal the screen scrolls naturally, so
    /// a buffer row's screen position is `row - viewport_top`. Changed rows
    /// are reached with relative cursor moves computed against the tracked
    /// hardware-cursor row (absolute row addressing silently corrupts the
    /// screen after the first scroll); a change above the scrolled-away
    /// viewport, or a width/height change, forces a full repaint.
    pub fn render(&mut self) {
        if self.stopped {
            return;
        }
        // Frame-budget clock: the event loop asks `frame_due_at` before
        // calling us, so a render start is what the 16 ms (60 fps) clamp
        // measures. Recording it here also covers direct callers/tests.
        *self
            .last_render
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Instant::now();
        // A dropped writer frame never reached the terminal. The diff
        // baseline (`previous_lines`) describes the last frame BUILT, not what
        // the screen shows, so diffing against it would skip the dropped
        // frame's rows forever. The next frame is a self-contained keyframe:
        // drop the diff baseline (full repaint, `2J` + home) but KEEP the
        // per-component block caches, so a drop never turns into a
        // whole-transcript re-render (the old `invalidate_frame` path did,
        // which made a slow writer slower).
        let drop_epoch = self.terminal.drop_epoch();
        let keyframe = drop_epoch != self.seen_drop_epoch;
        if keyframe {
            self.seen_drop_epoch = drop_epoch;
            self.invalidate_diff_baseline();
        }
        self.render_frame();
        if keyframe {
            // The keyframe carries the complete screen state. If enqueuing it
            // dropped an older still-queued frame, that drop is superseded by
            // this keyframe: consume the epoch here so `needs_keyframe()` does
            // not request full repaints forever while the writer is behind
            // (a self-sustaining 60 fps full-frame loop). A normal diff frame
            // that drops an older queued frame leaves the epoch unconsumed,
            // so the next frame still gets its one recovery keyframe.
            self.seen_drop_epoch = self.terminal.drop_epoch();
        }
    }

    /// Render body of [`TuiCore::render`] after the keyframe decision was
    /// made.
    fn render_frame(&mut self) {
        // Send the OSC 7501 support query with the first frame (upstream sends
        // it during start(); the negotiation itself runs at most once).
        self.terminal.begin_program_status_negotiation();
        let width = self.terminal.columns();
        let height = self.terminal.rows().max(1);
        let width_changed = self.previous_width != 0 && self.previous_width != width;
        let height_changed = self.previous_height != 0 && self.previous_height != height;
        // Buffer length of the previous frame (upstream `previousBufferLength`).
        let previous_buffer_length = if self.previous_height > 0 {
            self.previous_viewport_top + self.previous_height
        } else {
            height
        };
        let mut prev_viewport_top = if height_changed {
            previous_buffer_length.saturating_sub(height)
        } else {
            self.previous_viewport_top
        };
        let mut viewport_top = prev_viewport_top;
        let mut hardware_cursor_row = self.hardware_cursor_row;
        let new_lines = self.frame_lines(width);

        // Snapshot the undecorated frame for the alt-screen interaction layer
        // (search corpus, selection extraction) and bump the frame version so
        // the search cache can skip unchanged frames.
        //
        // The fresh frame is MOVED into the snapshot slot; the buffer it
        // displaces (the previous frame's raw rows) becomes this frame's work
        // buffer, which the decorator and diff paths use. The two frame pools
        // therefore swap roles every frame — snapshot this frame, work buffer
        // next frame — and neither is ever re-allocated per row.
        //
        // Only rows whose raw content actually changed are copied into the
        // work buffer (`clone_from` reuses each `String`'s allocation). An
        // unchanged row already holds the exact bytes the snapshot wants (it
        // is the same row of the previous raw frame), so it is reused in
        // place. The old code copied every row of the frame here — an
        // O(frame bytes) memcpy on top of the diff scan, whole-transcript
        // sized in regular mode — while a steady frame now copies zero rows.
        // The equality test costs the same O(frame) scan the diff pass below
        // already pays, but writes nothing and allocates nothing.
        self.frame_version = self.frame_version.wrapping_add(1);
        let new_frame_len = new_lines.len();
        let mut new_lines = std::mem::replace(&mut self.last_frame, new_lines);
        let old_frame_len = new_lines.len();
        new_lines.resize_with(self.last_frame.len(), String::new);
        // The counters take one relaxed add of the locally accumulated values
        // (see [`FrameWork`]); they count actual row copies, not rows visited.
        let mut snapshot_rows = 0u64;
        let mut snapshot_bytes = 0u64;
        let mut changed_rows: Option<(usize, usize)> = None;
        if let Some(dirty) = self.last_frame_dirty.clone() {
            // The frame builder's exact dirty intervals already compared the
            // fresh frame against this same previous-raw buffer. Copy only the
            // marked rows into the recycled work buffer instead of scanning
            // every row of a long transcript again — and walk the coalesced
            // intervals, never a per-row vector.
            for range in dirty.ranges() {
                for index in range.start..range.end {
                    if index >= self.last_frame.len() {
                        continue;
                    }
                    new_lines[index].clone_from(&self.last_frame[index]);
                    snapshot_rows += 1;
                    snapshot_bytes += self.last_frame[index].len() as u64;
                    changed_rows = Some(match changed_rows {
                        Some((first, _)) => (first, index),
                        None => (index, index),
                    });
                }
            }
        } else {
            for (index, (line, snapshot)) in
                new_lines.iter_mut().zip(self.last_frame.iter()).enumerate()
            {
                if line == snapshot {
                    continue;
                }
                line.clone_from(snapshot);
                snapshot_rows += 1;
                snapshot_bytes += snapshot.len() as u64;
                changed_rows = Some(match changed_rows {
                    Some((first, _)) => (first, index),
                    None => (index, index),
                });
            }
        }
        // A frame-length change realigns every row from the shorter end, so
        // the search cache must not trust a narrow range; mark the whole
        // (new) frame changed.
        if old_frame_len != new_frame_len {
            changed_rows = Some((0, new_frame_len.saturating_sub(1)));
        }
        self.last_frame_changed_rows = changed_rows;
        FRAME_WORK
            .snapshot_rows
            .fetch_add(snapshot_rows, Ordering::Relaxed);
        FRAME_WORK
            .snapshot_bytes
            .fetch_add(snapshot_bytes, Ordering::Relaxed);

        // Viewport layout update (upstream `ScrollView.updateLayout`): the
        // frame's transcript extent decides whether a following viewport
        // re-anchors at the end or a pinned one absorbs the growth. Runs
        // before the render path is chosen, so a pinned view at offset 0 that
        // just grew switches to the windowed path in the same frame.
        let geometry =
            crate::core::scroll_math::viewport_geometry(new_lines.len(), self.dock_height, height);
        self.update_viewport_layout(geometry.transcript_end, geometry.max_offset);

        // Scrolled (windowed) render: paint the transcript slice `offset`
        // rows above the frame end plus the dock (upstream fullscreen
        // ScrollView scrollback with a follow-end dock). Always a full
        // repaint — the window replaces the whole screen.
        //
        // P0.3: with the windowed viewport on (the app owns the alt screen
        // and the transcript materializes only a bounded band), the FOLLOW
        // case takes the exact same path at `offset == 0`: the band frame
        // assembled by `frame_lines` is already bounded by the caller's
        // window budgets, and painting its last viewport is O(visible rows)
        // instead of O(transcript).
        if self.scroll_offset > 0 || self.windowed_viewport {
            self.render_scrolled(&new_lines, height);
            self.max_lines_rendered = self.max_lines_rendered.max(new_lines.len());
            // The windowed path paints its own (scratch-recycled) buffer; the
            // full-frame copy it sliced from is dead and returns to the pool.
            self.frame_scratch = new_lines;
            return;
        }

        // Decoration pass for the follow-end path. Only visible rows are
        // decorated: the diff path cannot reach rows above the viewport
        // without a full repaint, and a change there would force one.
        // One dock/transcript definition for the whole renderer (see
        // `core::scroll_math::viewport_geometry`): the follow path, the
        // scrolled path and [fitted] window might otherwise disagree about
        // where the dock starts (the old inline `min(len)` form skipped the
        // rows-1 clamp the scrolled path applies).
        let geometry = crate::core::scroll_math::viewport_geometry(
            new_lines.len(),
            self.dock_height,
            height,
        );
        let transcript_end = geometry.transcript_end;
        let decorated = self.apply_decorator(
            &mut new_lines,
            FrameDecorateContext {
                width,
                windowed: false,
                window_start: prev_viewport_top,
                dock_start: transcript_end,
                visible_top: prev_viewport_top,
                transcript_end,
                scroll_offset: 0,
            },
        );
        if decorated {
            // The decorator paints into the raw frame in the follow path;
            // the pool no longer holds raw bytes for the next cache hit.
            self.frame_scratch_raw = false;
        }

        // No whole-frame reset pass any more: every write path appends the
        // per-line reset lazily to the rows it writes (see
        // [`TuiCore::append_line_reset`]), and the baseline keeps exactly the
        // bytes the terminal received, so change detection and the stored
        // frame still agree.

        // Full repaint + shared hardware-cursor/viewport bookkeeping
        // (upstream `fullRender`): after writing every line the cursor sits
        // on the last content row in buffer coordinates, and the viewport
        // bottoms out at the end of the (possibly taller-than-screen) frame.
        // Takes the frame by value: every caller returns right after, so the
        // written frame moves into `previous_lines` instead of being copied.
        // Every row is written here, so every row gets the lazy reset and the
        // baseline carries it.
        let full_render =
            |core: &mut Self, mut new_lines: Vec<String>, clear: bool, screen_clear: bool| {
                // A full repaint writes every row: publish that as this
                // frame's dirty-row work instead of the builder's partial set.
                core.set_frame_dirty_stats(new_lines.len() as u64, 0);
                let mut out = String::from("\x1b[?2026h");
                if clear {
                    // Upstream `fullRender(true)`: clear screen + home + `3J`
                    // (scrollback). The `3J` is only safe when the frame below
                    // re-emits the whole transcript — then the erased rows are
                    // rewritten in this very frame. A WINDOWED frame carries
                    // just the tail, so `3J` there would delete history the
                    // re-write cannot restore (PIR-TUI-027); it keeps the
                    // screen clear only.
                    if core.frame_is_complete_transcript {
                        out.push_str("\x1b[2J\x1b[H\x1b[3J");
                    } else {
                        out.push_str("\x1b[2J\x1b[H");
                    }
                } else if screen_clear {
                    // Writer-drop keyframe: erase the visible screen (stale rows
                    // below a shrunk frame) without touching scrollback.
                    out.push_str("\x1b[2J\x1b[H");
                } else {
                    // First render onto a clean screen: the cursor is assumed to
                    // be at home already (upstream comment), but emitting `H`
                    // keeps this correct if it is not.
                    out.push_str("\x1b[H");
                }
                for (i, line) in new_lines.iter_mut().enumerate() {
                    if i > 0 {
                        out.push_str("\r\n");
                    }
                    out.push_str("\x1b[2K");
                    Self::clamp_row_width(line, width);
                    Self::append_line_reset(line);
                    out.push_str(line);
                }
                Self::count_reset_rows(new_lines.len() as u64);
                let buffer_length = height.max(new_lines.len());
                let viewport_top = buffer_length.saturating_sub(height);
                let moved = core.append_cursor_sync(
                    &mut out,
                    new_lines.len().saturating_sub(1),
                    new_lines.len(),
                    viewport_top,
                    false,
                );
                out.push_str("\x1b[?2026l");
                core.terminal.write_owned(out);
                let last_row = new_lines.len().saturating_sub(1);
                let frame_len = new_lines.len();
                // The written frame becomes the baseline; the baseline it retires
                // is dead and goes back to the raw-frame pool. The retired rows
                // carry the lazy per-line reset this path appended — strip it so
                // the pool holds the raw content the next frame's exact-content
                // compare expects (otherwise every row would look changed again).
                let mut retired = std::mem::replace(&mut core.previous_lines, new_lines);
                for row in &mut retired {
                    if row.ends_with(SEGMENT_RESET) {
                        let raw_len = row.len() - SEGMENT_RESET.len();
                        row.truncate(raw_len);
                    }
                }
                core.frame_scratch = retired;
                // The retired baseline is the frame BEFORE this one, not the
                // raw frame this build just produced: the next frame's cache
                // hits must compare before trusting the pooled rows. (The
                // diff path hands over its own `new_lines` work buffer, which
                // is the exact raw frame; only this full-render branch swaps
                // in the retired baseline.)
                core.frame_scratch_raw = false;
                // Upstream `maxLinesRendered`: a clearing full render resets
                // the working-area high-water mark to the written frame; the
                // non-clearing first paint grows it. A screen-only clear
                // (`screen_clear`: PIR-TUI-027's shrink repaint and the
                // writer-drop keyframe) also re-anchors the working area — the
                // screen it compared against was just erased — so it resets
                // the mark too.
                core.max_lines_rendered = if clear || screen_clear {
                    frame_len
                } else {
                    core.max_lines_rendered.max(frame_len)
                };
                core.previous_width = width;
                core.previous_height = height;
                core.hardware_cursor_row = moved.unwrap_or(last_row);
                core.previous_viewport_top = viewport_top;
                core.last_window_start = core.previous_viewport_top;
                core.publish_follow_layout(frame_len);
            };

        if self.previous_lines.is_empty() && !width_changed && !height_changed {
            // `invalidate_frame` was called (overlay swapped the alternate
            // screen out): rows below the new content are stale even though
            // the renderer has no cached frame, so the first repaint must
            // clear.
            let clear = std::mem::take(&mut self.force_clear);
            let screen_clear = std::mem::take(&mut self.force_screen_clear);
            full_render(self, new_lines, clear, screen_clear);
            return;
        }
        if width_changed || height_changed {
            self.force_screen_clear = false;
            full_render(self, new_lines, true, false);
            return;
        }

        // Upstream `tui-main-screen.ts` clearOnShrink gate: content shrank
        // below the tallest frame painted since the last clearing full render
        // and the setting asks for it → full repaint that re-anchors the
        // working area and resets `max_lines_rendered`. Default false keeps
        // the diff path, which clears only the rows the previous frame owned,
        // avoiding the flicker of a full redraw on every shrink.
        // (Upstream also skips while overlay entries are open; this renderer
        // has no overlay entries — dialogs live in the frame's dock.)
        //
        // PIR-TUI-027 deliberately DIVERGES from upstream here: upstream's
        // `fullRender(true)` emits `3J`, erasing the terminal's scrollback.
        // The scrollback is exactly the transcript history of a regular-mode
        // run, so losing it to a cosmetic reflow is "discarding visible
        // information for a repaint" (PROTOCOL v8 §1/§5c). The repaint still
        // clears the screen (`2J` + home), which is all the shrink needs: no
        // stale rows survive and no scrollback is touched.
        if self.clear_on_shrink
            && !self.previous_lines.is_empty()
            && new_lines.len() < self.max_lines_rendered
        {
            full_render(self, new_lines, false, true);
            return;
        }

        // Find first and last changed lines. The scan covers both sides of
        // the frame (`max_lines`), so an unchanged 3000-row frame still costs
        // 3000 compares; the counter pins that (see [`FrameWork`]). The
        // baseline rows carry the lazy per-line reset (see
        // [`TuiCore::append_line_reset`]), so the compare strips that suffix:
        // a row that is unchanged modulo the reset is NOT a change (the reset
        // is a write-time artifact, not content).
        let max_lines = new_lines.len().max(self.previous_lines.len());
        let mut first_changed: isize = -1;
        let mut last_changed: isize = -1;
        // The frame builder already compared every row it copied into the
        // canvas. When that comparison ran against the previous frame's RAW
        // rows (no decorator/clamp rewrote the pool), its dirty markers are
        // exact and the regular path need not scan unchanged rows again.
        // `None` falls back to the full-frame scan.
        let decorator_paints = self.decorator_may_paint();
        let marker_dirty = if !decorator_paints {
            self.last_frame_dirty.take()
        } else {
            self.last_frame_dirty = None;
            None
        };
        let mut scanned_rows = 0u64;
        let mut skipped_rows = 0u64;
        if let Some(dirty) = marker_dirty {
            // `dirty` is a coalesced interval set; rows past the new length
            // are the shrink's removals.
            if let (Some(first), Some(last_end)) = (dirty.first_row(), dirty.last_row_end()) {
                first_changed = first as isize;
                last_changed = last_end.saturating_sub(1) as isize;
            }
            skipped_rows = (max_lines as u64).saturating_sub(dirty.rows() as u64);
        } else {
            for i in 0..max_lines {
                let old = self.previous_lines.get(i).map(String::as_str).unwrap_or("");
                let new = new_lines.get(i).map(String::as_str).unwrap_or("");
                let old = old.strip_suffix(SEGMENT_RESET).unwrap_or(old);
                if old != new {
                    if first_changed == -1 {
                        first_changed = i as isize;
                    }
                    last_changed = i as isize;
                }
            }
            scanned_rows = max_lines as u64;
        }
        FRAME_WORK
            .diff_scanned_rows
            .fetch_add(scanned_rows, Ordering::Relaxed);
        FRAME_WORK
            .diff_skipped_rows
            .fetch_add(skipped_rows, Ordering::Relaxed);
        // Per-core copy of the same measurement (the process-wide counter is
        // shared with parallel tests).
        self.last_frame_work.diff_scanned_rows = scanned_rows;
        self.last_frame_work.diff_skipped_rows = skipped_rows;
        let appended_lines = new_lines.len() > self.previous_lines.len();
        if appended_lines {
            if first_changed == -1 {
                first_changed = self.previous_lines.len() as isize;
            }
            last_changed = new_lines.len() as isize - 1;
        }
        if first_changed == -1 {
            // Nothing changed: keep the frame cache and refresh only the
            // viewport bookkeeping (upstream no-changes path). The unchanged
            // copy is dead — park it in the raw-frame pool.
            let frame_len = new_lines.len();
            self.frame_scratch = new_lines;
            self.max_lines_rendered = self.max_lines_rendered.max(frame_len);
            self.previous_viewport_top = prev_viewport_top;
            self.previous_height = height;
            // Upstream's no-changes branch still calls
            // `positionHardwareCursor`: the terminal can move the cursor
            // without producing input (Windows IME composition/candidate UI),
            // so re-anchor it to the focused cell even when no row changed.
            // Otherwise the next frame's relative moves start from a stale
            // `hardware_cursor_row` and the frame drifts.
            let mut cursor_out = String::new();
            let moved = self.append_cursor_sync(
                &mut cursor_out,
                // FIX-B06: the cursor's real row is `hardware_cursor_row`,
                // not the frame's last row — the dock cell may sit above it,
                // and using `frame_len - 1` would move the cursor by that
                // offset again on every unchanged frame (drift).
                self.hardware_cursor_row,
                frame_len,
                prev_viewport_top,
                false,
            );
            if !cursor_out.is_empty() {
                self.terminal.write_owned(cursor_out);
            }
            if let Some(row) = moved {
                self.hardware_cursor_row = row;
            }
            self.publish_follow_layout(frame_len);
            return;
        }
        let first_changed = first_changed as usize;

        // All changes are in deleted lines: clear the extra rows below the
        // new content without scrolling, then move back (upstream branch).
        if first_changed >= new_lines.len() {
            if self.previous_lines.len() > new_lines.len() {
                let target_row = new_lines.len().saturating_sub(1);
                if target_row < prev_viewport_top {
                    // The end of the new content scrolled away: the removed
                    // tail is not reachable on screen.
                    full_render(self, new_lines, true, false);
                    return;
                }
                let extra_lines = self.previous_lines.len() - new_lines.len();
                if extra_lines > height {
                    full_render(self, new_lines, true, false);
                    return;
                }
                let mut out = String::from("\x1b[?2026h");
                // Move to the last new row (relative move; both rows are in
                // buffer coordinates).
                let line_diff = (target_row as isize - viewport_top as isize)
                    - (hardware_cursor_row as isize - prev_viewport_top as isize);
                if line_diff > 0 {
                    out.push_str(&format!("\x1b[{line_diff}B"));
                } else if line_diff < 0 {
                    out.push_str(&format!("\x1b[{}A", -line_diff));
                }
                out.push('\r');
                let clear_start_offset: isize = if new_lines.is_empty() { 0 } else { 1 };
                if clear_start_offset > 0 {
                    out.push_str(&format!("\x1b[{clear_start_offset}B"));
                }
                for i in 0..extra_lines {
                    out.push_str("\r\x1b[2K");
                    if i < extra_lines - 1 {
                        out.push_str("\x1b[1B");
                    }
                }
                let move_back = (extra_lines as isize - 1 + clear_start_offset).max(0);
                if move_back > 0 {
                    out.push_str(&format!("\x1b[{move_back}A"));
                }
                let moved = self.append_cursor_sync(
                    &mut out,
                    target_row,
                    new_lines.len(),
                    prev_viewport_top,
                    false,
                );
                out.push_str("\x1b[?2026l");
                self.terminal.write_owned(out);
                self.hardware_cursor_row = moved.unwrap_or(target_row);
                // No content row is written on this branch (only the extra
                // rows below the new end are cleared), so no reset is
                // appended: the surviving baseline rows keep the bytes they
                // were written with. The raw frame returns to the pool.
                self.previous_lines.truncate(new_lines.len());
                let frame_len = new_lines.len();
                self.max_lines_rendered = self.max_lines_rendered.max(frame_len);
                self.frame_scratch = new_lines;
                self.previous_width = width;
                self.previous_height = height;
                self.previous_viewport_top = prev_viewport_top;
                self.publish_follow_layout(frame_len);
            }
            return;
        }

        // Differential rendering can only touch rows that were actually
        // visible; a change above the previous viewport shifts every visible
        // row, so the band below is rewritten in full (upstream guard).
        //
        // The rewrite starts at `ESC[H` and prefixes every row with `2K`, so a
        // frame that COVERS the viewport (`new_lines.len() >= height`)
        // overwrites every visible cell by itself: the clearing variant's
        // `2J` (and its scrollback `3J`) only added a visible full-screen
        // flash on every streamed re-wrap (measured 2-13 `2J` clears per
        // turn, the most visible part of the repaint storm). Keep the wipe
        // only when the frame is SHORTER than the screen — then rows below
        // it would otherwise survive with stale content.
        if first_changed < prev_viewport_top {
            let covers_viewport = new_lines.len() >= height.max(1);
            full_render(self, new_lines, !covers_viewport, false);
            return;
        }

        let render_end = (last_changed as usize).min(new_lines.len() - 1);
        // The baseline keeps one row per frame row: rows the frame grew past
        // the old end are appended here (every appended row sits inside the
        // written range below), and rows below a shrunk frame's end are
        // dropped after the screen cleaned them up.
        let previous_len = self.previous_lines.len();
        self.previous_lines
            .resize_with(new_lines.len(), String::new);
        // Write the rows this path repaints into the baseline as well — they
        // are exactly the bytes the terminal receives, lazy reset included —
        // and leave every row outside the written range untouched (its screen
        // bytes ARE the baseline bytes of the frame that wrote it).
        // `clone_from` reuses each baseline row's allocation, so a one-row
        // spinner tick copies one row, not the whole frame.
        let mut clamped = false;
        for i in first_changed..=render_end {
            clamped |= Self::clamp_row_width(&mut new_lines[i], width);
            self.previous_lines[i].clone_from(&new_lines[i]);
            Self::append_line_reset(&mut self.previous_lines[i]);
        }
        Self::count_reset_rows((render_end - first_changed + 1) as u64);
        let append_start = appended_lines && first_changed == previous_len && first_changed > 0;
        let prev_viewport_bottom = prev_viewport_top + height - 1;
        let move_target_row = if append_start {
            first_changed - 1
        } else {
            first_changed
        };

        let mut out = String::from("\x1b[?2026h");
        if move_target_row > prev_viewport_bottom {
            // The target row sits below the old viewport: scroll the screen
            // down to it first (upstream scroll-by-`\r\n` branch).
            let current_screen_row = (hardware_cursor_row as isize - prev_viewport_top as isize)
                .clamp(0, height as isize - 1) as usize;
            let move_to_bottom = height - 1 - current_screen_row;
            if move_to_bottom > 0 {
                out.push_str(&format!("\x1b[{move_to_bottom}B"));
            }
            let scroll = move_target_row - prev_viewport_bottom;
            out.push_str(&"\r\n".repeat(scroll));
            prev_viewport_top += scroll;
            viewport_top += scroll;
            hardware_cursor_row = move_target_row;
        }

        // Move the cursor to the row the repaint starts at (relative move
        // from the tracked hardware position; both are buffer rows).
        let line_diff = (move_target_row as isize - viewport_top as isize)
            - (hardware_cursor_row as isize - prev_viewport_top as isize);
        if line_diff > 0 {
            out.push_str(&format!("\x1b[{line_diff}B"));
        } else if line_diff < 0 {
            out.push_str(&format!("\x1b[{}A", -line_diff));
        }
        if append_start {
            out.push_str("\r\n");
        } else {
            out.push('\r');
        }

        // Repaint only the changed range (reduces flicker when a single line
        // changes, e.g. the spinner). The rows come from the baseline, which
        // holds byte-identical content plus this frame's lazy reset.
        for i in first_changed..=render_end {
            if i > first_changed {
                out.push_str("\r\n");
            }
            out.push_str("\x1b[2K");
            out.push_str(&self.previous_lines[i]);
        }

        // Track where the cursor ended up after rendering.
        let mut final_cursor_row = render_end;
        // If the frame shrank, clear the leftover rows below the new content
        // and move back to the end of the new content (upstream shrink
        // cleanup inside the diff path). `previous_len` is the baseline
        // length BEFORE this frame's write (the rows still on screen).
        if previous_len > new_lines.len() {
            if render_end < new_lines.len() - 1 {
                let move_down = new_lines.len() - 1 - render_end;
                out.push_str(&format!("\x1b[{move_down}B"));
                final_cursor_row = new_lines.len() - 1;
            }
            let extra_lines = previous_len - new_lines.len();
            for _ in new_lines.len()..previous_len {
                out.push_str("\r\n\x1b[2K");
            }
            out.push_str(&format!("\x1b[{extra_lines}A"));
        }

        let new_viewport_top = prev_viewport_top.max(final_cursor_row.saturating_sub(height - 1));
        let moved = self.append_cursor_sync(
            &mut out,
            final_cursor_row,
            new_lines.len(),
            new_viewport_top,
            false,
        );
        out.push_str("\x1b[?2026l");
        self.terminal.write_owned(out);
        self.hardware_cursor_row = moved.unwrap_or(final_cursor_row);
        self.previous_viewport_top = new_viewport_top;
        // The baseline stays in place (it holds the live rows for the next
        // diff, reset included); the rows the frame shrank past are dropped,
        // and the raw frame returns to the pool.
        self.previous_lines.truncate(new_lines.len());
        let frame_len = new_lines.len();
        self.max_lines_rendered = self.max_lines_rendered.max(frame_len);
        self.frame_scratch = new_lines;
        self.frame_scratch_raw = self.frame_scratch_raw && !clamped;
        self.previous_width = width;
        self.previous_height = height;
        self.last_window_start = self.previous_viewport_top;
        self.publish_follow_layout(frame_len);
    }
}
