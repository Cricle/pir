use super::*;

impl TuiCore {
    /// Publish the follow path's painted layout for the mouse mapping (see
    /// [`PaintedLayout`]). The follow frame writes the whole undecorated frame
    /// with its top row at `last_window_start`, so every on-screen row's
    /// buffer index is `last_window_start + screen_row` — the dock rows
    /// included, which is what makes the editor/footer rows selectable.
    ///
    /// `window_len` counts the TRANSCRIPT rows only (`transcript_end` may sit
    /// below `window_start` when the frame is shorter than the screen, in
    /// which case the window starts inside the dock and the dock's own rows do
    /// not follow it); the dock is always the last `dock_len` frame rows, so a
    /// screen row past the painted frame maps to `None` instead of wrapping
    /// into the dock.
    pub(crate) fn publish_follow_layout(&mut self, frame_len: usize) {
        // Same geometry definition the scrolled path and the scroll math use
        // (`core::scroll_math::viewport_geometry`), so the mouse mapping can
        // never anchor the dock on a different row than the painter did.
        let geometry = crate::core::scroll_math::viewport_geometry(
            frame_len,
            self.dock_height,
            self.rows().max(1),
        );
        let dock = self.dock_height.min(frame_len);
        let transcript_end = geometry.transcript_end;
        let window_start = self.last_window_start.min(transcript_end);
        self.painted_layout = PaintedLayout {
            windowed: false,
            window_start,
            window_len: transcript_end.saturating_sub(window_start),
            transcript_end,
            dock_len: dock,
            frame_len,
        };
    }

    /// Publish the scrolled path's painted layout: a transcript window
    /// (`window_start`, `window_len` rows) with the dock painted directly
    /// below it, so screen rows past `window_len` map to
    /// `transcript_end + (row - window_len)`.
    fn publish_scrolled_layout(
        &mut self,
        frame_len: usize,
        window_start: usize,
        window_len: usize,
        dock_len: usize,
    ) {
        self.painted_layout = PaintedLayout {
            windowed: true,
            window_start,
            window_len,
            transcript_end: frame_len.saturating_sub(dock_len),
            dock_len,
            frame_len,
        };
    }

    /// The scrolled render path: paint `[transcript_end - offset - viewport_h,
    /// transcript_end - offset)` plus the dock as a full repaint (upstream
    /// fullscreen mode paints the ScrollView window over the static dock).
    /// The offset is first compensated for transcript growth (see
    /// [`compensated_scroll_offset`]) so the viewport stays pinned while the
    /// stream appends.
    pub(crate) fn render_scrolled(&mut self, new_lines: &[String], height: usize) {
        let width = self.terminal.columns();
        // Same geometry `render` used for the viewport update
        // (`viewport_geometry`): the offset is already compensated for this
        // frame, so only the bounds clamp is left.
        let geometry =
            crate::core::scroll_math::viewport_geometry(new_lines.len(), self.dock_height, height);
        let transcript_end = geometry.transcript_end;
        let viewport_h = geometry.viewport_height;
        let max = geometry.max_offset;
        let offset = self.scroll_offset.min(max);
        let end = transcript_end.saturating_sub(offset);
        let start = end.saturating_sub(viewport_h);

        // Recycle the scratch buffer (the baseline `previous_lines` retired
        // one scrolled frame earlier) instead of allocating a fresh painted
        // frame every frame: `clone_from` reuses each `String`'s allocation,
        // and every slot below is overwritten, so the pool's stale contents
        // never reach the frame.
        let mut painted = std::mem::take(&mut self.scrolled_scratch);
        let window = &new_lines[start..end];
        let dock = &new_lines[transcript_end..];
        painted.resize_with(window.len() + dock.len(), String::new);
        for (line, source) in painted.iter_mut().zip(window.iter().chain(dock.iter())) {
            line.clone_from(source);
        }
        let dock_start = window.len();

        // Kitty crop parity, callers 1+2 of upstream `cropKittyImageLine`
        // (`layout.ts:339-344` and `:359-378` in `paintBox`). A placement
        // whose block is clipped by the viewport bottom or whose first row
        // scrolled off the top re-paints with the source-rectangle controls
        // (`y=`/`h=`/`r=`) instead of losing its image line; every no-op case
        // (including no registered metadata) leaves the bytes untouched.
        //
        // 1. Bottom clip (upstream `layout.ts:339-344`): an image line inside
        //    the viewport whose reservation rows run past the window end
        //    paints only the visible rows (`crop(line, 0, visibleRows)`),
        //    where the window end is the box's clip bottom.
        for index in 0..dock_start {
            let Some(metadata) = crate::core::kitty::get_kitty_image_metadata(&painted[index])
            else {
                continue;
            };
            let visible_rows = metadata.rows.min(dock_start - index);
            if visible_rows < metadata.rows {
                painted[index] = crate::core::kitty::crop_kitty_image_line(
                    &painted[index],
                    0,
                    visible_rows as i64,
                );
            }
        }
        // 2. Image line above the viewport (upstream `layout.ts:359-378`):
        //    find the nearest image line within `getMaxKittyImageRows` above
        //    the window top and re-paint its crop at the viewport's top row.
        //    `start > 0` is the upstream `scrollTop > 0` guard: `start` is
        //    the transcript row painted at the window top (the window is
        //    bottom-anchored like upstream's follow-end scrollTop).
        if start > 0 {
            let min_row = start.saturating_sub(crate::core::kitty::get_max_kitty_image_rows());
            for image_row in (min_row..start).rev() {
                let image_line = &new_lines[image_row];
                if !crate::core::kitty::is_image_line(image_line) {
                    continue;
                }
                let Some(metadata) = crate::core::kitty::get_kitty_image_metadata(image_line)
                else {
                    continue;
                };
                let hidden_rows = start - image_row;
                if hidden_rows < metadata.rows {
                    let visible_rows = dock_start.min(metadata.rows - hidden_rows);
                    painted[0] = crate::core::kitty::crop_kitty_image_line(
                        image_line,
                        hidden_rows as i64,
                        visible_rows as i64,
                    );
                }
                break;
            }
        }

        let _ = self.apply_decorator(
            &mut painted,
            FrameDecorateContext {
                width,
                windowed: true,
                window_start: start,
                dock_start,
                visible_top: 0,
                transcript_end,
                scroll_offset: offset,
            },
        );
        // The alt screen paints a fixed `height`-row viewport with no scroll
        // margin: one over-wide row would wrap and scroll every later frame
        // upward (upstream truncates here before diffing). Clamp after the
        // decorator so overlays/scrollbars compose into the same guard.
        for row in painted.iter_mut() {
            Self::clamp_row_width(row, width);
        }
        // No whole-window reset pass: the write branches below append the
        // per-line reset to the rows they actually write (see
        // [`TuiCore::append_line_reset`]), and the diff branch keeps the
        // baseline rows (reset included) for every row it does not write.

        // Line-level diff against the previous frame (upstream
        // tui-alt-screen.ts doRender): the scrolled window is a fixed
        // full-screen viewport, so a row's screen position equals its index
        // in `painted` and changed rows are reached with absolute addressing
        // (`ESC[{row};1H`), matching upstream's per-row diff. A full repaint
        // is kept whenever the previous frame's rows do not line up with the
        // screen: a follow-mode frame taller than the terminal scrolls away
        // (its `previous_viewport_top` is > 0, which also makes its line
        // count differ from the window), and width/height/invalidate changes
        // re-anchor the screen. In every diffable case the previous frame is
        // itself top-anchored (a scrolled frame or a follow frame that fit
        // the screen), so the mapping painted[i] <-> screen row i holds for
        // both frames.
        // The baseline is read before the end-of-frame buffer swap below, and
        // lives in a different buffer than `painted` (the scratch pool never
        // aliases `previous_lines`).
        let prev_len = self.previous_lines.len();
        let diffable = !painted.is_empty()
            && self.previous_width == width
            && self.previous_height == height
            && prev_len == painted.len();
        // The scrolled frame IS the screen: the dock bottoms it out, so the
        // hardware cursor sync addresses its cell row directly (CUP).
        let from_row = painted.len().saturating_sub(1);
        let total = painted.len();
        let moved;
        if diffable {
            // Reset-aware compare against the baseline (whose rows carry the
            // lazy reset of the frame that wrote them): rows that match are
            // NOT rewritten and keep their baseline bytes; changed rows get
            // the reset and are carried into the baseline, exactly the bytes
            // the diff output writes.
            let mut changed: Vec<usize> = Vec::new();
            for (index, row) in painted.iter_mut().enumerate() {
                let baseline = &self.previous_lines[index];
                if baseline.strip_suffix(SEGMENT_RESET).unwrap_or(baseline) == *row {
                    continue;
                }
                changed.push(index);
                Self::append_line_reset(row);
                self.previous_lines[index].clone_from(row);
            }
            // `scrolled_diff_output` unconditionally rewrites the last row
            // (cursor anchoring), so that row is always written too — with
            // the reset even when unchanged (its baseline row already carries
            // the identical content + reset).
            let last = painted.len() - 1;
            let last_unchanged = changed.last() != Some(&last);
            if last_unchanged {
                Self::append_line_reset(&mut painted[last]);
            }
            self.set_frame_dirty_stats(changed.len() as u64 + u64::from(last_unchanged), 0);
            Self::count_reset_rows(changed.len() as u64 + u64::from(last_unchanged));
            let mut out = scrolled_diff_output(&painted, &changed);
            moved = self.append_cursor_sync(&mut out, from_row, total, 0, true);
            self.terminal.write_owned(out);
            // The window copy is dead; the baseline stays in place.
            self.scrolled_scratch = painted;
        } else {
            // Every row is written: every row gets the lazy reset, and the
            // painted window becomes the baseline.
            self.set_frame_dirty_stats(painted.len() as u64, 0);
            for row in painted.iter_mut() {
                Self::append_line_reset(row);
            }
            Self::count_reset_rows(painted.len() as u64);
            let mut out = String::new();
            let forced_clear = std::mem::take(&mut self.force_clear);
            // A geometry change (width/height) or an explicit invalidate
            // re-anchors the surface: the terminal's own content is not
            // addressable under the new geometry, so keep the upstream
            // clear. A PURE row-count change (the streaming window growing
            // one row at a time) does not: the paint below rewrites the
            // whole viewport from home and blanks the rows under it, which
            // ends in the same state as the clear without the visible
            // full-screen flash (measured 13 `2J` flashes in a 25 tok/s
            // turn — one per row the answer grew).
            let geometry_changed =
                self.previous_width != width || self.previous_height != height;
            if forced_clear {
                // Same rule as the main path's clearing full render: a
                // windowed (tail-only) surface has no rows above the band to
                // re-emit, so it keeps the screen clear only (PIR-TUI-027).
                out.push_str(if self.frame_is_complete_transcript {
                    "\x1b[2J\x1b[H\x1b[3J"
                } else {
                    "\x1b[2J\x1b[H"
                });
            }
            self.force_screen_clear = false;
            if forced_clear || geometry_changed {
                // `scrolled_full_output` starts with `2J` + home itself; the
                // writer-drop keyframe flag needs no extra bytes here.
                out.push_str(&scrolled_full_output(&painted));
            } else {
                out.push_str(&scrolled_repaint_output(&painted, height));
            }
            moved = self.append_cursor_sync(&mut out, from_row, total, 0, true);
            self.terminal.write_owned(out);
            // Park the retired baseline in the recycle pool (the buffer that
            // was `previous_lines` two frames ago becomes this frame's
            // scratch); the live baseline and the scratch stay distinct
            // buffers.
            self.scrolled_scratch = std::mem::replace(&mut self.previous_lines, painted);
        }
        self.previous_width = width;
        self.previous_height = height;
        self.hardware_cursor_row = moved.unwrap_or(from_row);
        // The window bottoms out at `height` rows; the follow-end bookkeeping
        // resumes from a full repaint when the offset returns to 0.
        self.previous_viewport_top = 0;
        self.last_window_start = start;
        self.publish_scrolled_layout(new_lines.len(), start, dock_start, dock.len());
    }

    /// Minimum interval between frame starts (upstream `requestRender`'s
    /// 16 ms clamp, i.e. at most ~60 rendered frames per second).
    pub fn min_frame_interval(&self) -> Duration {
        self.min_frame
    }

    /// Whether a frame may start at `now`. `input_priority` bypasses the
    /// clamp so a key/paste/mouse event is painted on the next loop pass
    /// instead of waiting out the remainder of the frame budget.
    pub fn frame_due_at(&self, now: Instant, input_priority: bool) -> bool {
        self.frame_due_within(now, input_priority, self.min_frame)
    }

    /// Whether a frame may start at `now`, against an explicit minimum
    /// interval instead of the input clamp.
    ///
    /// The event loop runs a slower STREAMING cadence (30 fps) than the
    /// 16 ms input clamp: a provider that emits a token every few ms used
    /// to paint one frame per drained delta burst (60 fps), rebuilding the
    /// whole frame model that often while a multi-token delta paints the
    /// same visible rows. Input still bypasses (typing must paint now), and
    /// the cadence drops back to [`TuiCore::min_frame_interval`] the moment
    /// the stream settles.
    pub fn frame_due_within(
        &self,
        now: Instant,
        input_priority: bool,
        min_frame: Duration,
    ) -> bool {
        if input_priority {
            return true;
        }
        now.saturating_duration_since(
            *self
                .last_render
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner),
        ) >= min_frame
    }

    /// The earliest instant at which the next non-input frame is due. The
    /// event loop clamps its poll timeout to this so a dirty final frame is
    /// never left unpainted just because no further event arrives.
    pub fn next_frame_deadline(&self) -> Instant {
        self.next_frame_deadline_within(self.min_frame)
    }

    /// [`TuiCore::next_frame_deadline`] against an explicit minimum interval
    /// (the event loop's streaming cadence while a run is in flight).
    pub fn next_frame_deadline_within(&self, min_frame: Duration) -> Instant {
        *self
            .last_render
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            + min_frame
    }

    /// Whether the writer dropped a queued frame after the last render
    /// started. Such a drop is only observed at the start of the NEXT render,
    /// so the event loop keeps the frame dirty for one more self-contained
    /// keyframe (and [`TuiCore::stop`] paints it if the run ends first).
    pub fn needs_keyframe(&self) -> bool {
        self.terminal.drop_epoch() != self.seen_drop_epoch
    }

    /// Request a render; coalesces to at most one frame per min_frame
    /// interval (upstream requestRender + 16ms clamp). Returns whether a
    /// frame was painted.
    pub fn request_render(&mut self) -> bool {
        self.request_render_with_priority(false)
    }

    /// Writer-drop recovery: keep every component/block row cache and drop
    /// only the line-diff baseline. The next [`TuiCore::render`] rebuilds the
    /// frame from the caches (a steady frame re-renders only blocks whose
    /// revisions moved) and WRITES every row, so the resulting chunk is a
    /// self-contained keyframe even though the terminal missed a previous
    /// diff chunk. Unlike [`TuiCore::invalidate_frame`] this never clears the
    /// per-block caches and never clears terminal scrollback.
    pub(crate) fn invalidate_diff_baseline(&mut self) {
        self.previous_lines.clear();
        self.previous_width = 0;
        self.previous_height = 0;
        self.hardware_cursor_row = 0;
        self.previous_viewport_top = 0;
        self.force_screen_clear = true;
        // The pinning baseline is meaningless for a full repaint; the next
        // frame re-anchors it.
        self.last_transcript_end = None;
    }

    /// Drop the cached frame so the next [`TuiCore::render`] is a full
    /// repaint. Used after an overlay flow swapped the alternate screen out
    /// (e.g. the `/resume` picker) and the diff renderer's cache is stale.
    ///
    /// The repaint CLEARS first (`2J` + home + `3J`, upstream
    /// `fullRender(true)` — the exact bytes a width change emits). Without
    /// the clear the whole frame is re-written on top of the existing
    /// content: on the main screen (tuiMode regular) the earlier copy is not
    /// erased, so once the frame is taller than the viewport the re-write
    /// scrolls the frame's head — the startup header included — back into the
    /// terminal's scrollback (startup block printed twice for one app start;
    /// see the `force_clear` field doc). Only the first paint of a run
    /// (`previous_lines` empty and no `invalidate_frame`) skips the clear.
    pub fn invalidate_frame(&mut self) {
        self.previous_lines.clear();
        // The component row caches describe a frame whose bytes the caller
        // has declared stale; the next frame must re-render every component.
        self.frame_slots.clear();
        // Pending dirty/deferred block ids refer to the slots just dropped.
        self.clear_pending_frame_work();
        self.previous_width = 0;
        self.previous_height = 0;
        self.hardware_cursor_row = 0;
        self.previous_viewport_top = 0;
        // The clear contract documented on `force_clear`: this call is the
        // only way to drop the cached frame, and the caller knows rows below
        // the new content are stale.
        self.force_clear = true;
        self.force_screen_clear = false;
        // P1-2: the pinning baseline is meaningless for the next (full)
        // repaint — the next frame re-anchors it instead of compensating
        // against a stale transcript length.
        self.last_transcript_end = None;
    }

    /// Drop the cached baseline so the next [`TuiCore::render`] is a full
    /// repaint that clears the SCREEN but keeps the terminal's scrollback.
    ///
    /// PIR-TUI-027: this is the rebase for a caller whose own frame head
    /// changed without the screen having been left (a regular-mode transcript
    /// window slide materializes/releases blocks at the band top). The old
    /// path used [`TuiCore::invalidate_frame`], whose repaint emits `2J` +
    /// home + `3J`; `3J` erases the terminal's scrollback, which on the main
    /// screen IS the user's transcript history — a bounded window slide
    /// therefore destroyed the history the user had already read. Emitting
    /// `2J` + home instead still guarantees no duplicated head (the screen is
    /// cleared before the re-write), while the rows already scrolled off stay
    /// scrollable.
    ///
    /// The per-block row caches are KEPT (unlike [`TuiCore::invalidate_frame`]):
    /// a window slide keeps the entries' containers, so the repaint re-renders
    /// only what moved instead of the whole band.
    pub fn invalidate_baseline_keep_scrollback(&mut self) {
        self.previous_lines.clear();
        self.previous_width = 0;
        self.previous_height = 0;
        self.hardware_cursor_row = 0;
        self.previous_viewport_top = 0;
        self.force_clear = false;
        self.force_screen_clear = true;
        // The clearing repaint below re-anchors the working area at its own
        // height, so the clearOnShrink high-water mark starts from empty
        // instead of comparing against a frame that is about to be erased.
        self.max_lines_rendered = 0;
        self.last_transcript_end = None;
    }

    pub fn stop(&mut self) {
        if self.stopped {
            return;
        }
        // The writer may have dropped the newest frame after the last render
        // (a drop during that render's enqueue is detected only on the next
        // render). Paint one last self-contained keyframe before teardown so
        // the final screen matches the content even when no event follows.
        if self.needs_keyframe() {
            self.render();
        }
        self.stopped = true;
        // Teardown is a synchronous direct-write path: give the async queue a
        // bounded chance to drain (the last frame must be on screen before
        // the cursor placement below), then write the stop sequences on the
        // calling thread so a congested queue cannot lose them.
        let _ = self.terminal.flush_bounded(STOP_FLUSH_TIMEOUT);
        // Remove the OSC 7501 status while stopped (upstream `stop()`); a
        // restart re-negotiates and reports again.
        self.terminal.stop_program_status();
        // Leave the output in place and move the cursor just below the
        // content so the shell prompt lands there (upstream
        // `beforeTerminalStop`: relative move from the tracked hardware row,
        // then a newline).
        if self.previous_lines.is_empty() {
            self.terminal.close_writer();
            return;
        }
        let target_row = self.previous_lines.len() as isize;
        let line_diff = target_row - self.hardware_cursor_row as isize;
        let mut out = String::from(" ");
        if line_diff > 0 {
            out.push_str(&format!("\x1b[{line_diff}B"));
        } else if line_diff < 0 {
            out.push_str(&format!("\x1b[{}A", -line_diff));
        }
        out.push_str("\r\n");
        self.terminal.write_sync(&out);
        // The cursor placement above was the last teardown write; stop the
        // writer thread so no queued frame can land after the surface restore.
        self.terminal.close_writer();
    }

    /// Width the last frame was rendered at (0 before the first render).
    /// Test-observable for the resize path (P1-5).
    pub fn last_render_width(&self) -> usize {
        self.previous_width
    }
}
