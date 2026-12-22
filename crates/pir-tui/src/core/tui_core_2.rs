use super::*;

impl TuiCore {
    /// Clamp one row to `width` visible cells (upstream alt-screen's
    /// `sliceByColumn(line, 0, width, true)`).
    ///
    /// A row wider than the terminal wraps onto a second physical line. The
    /// renderer's next `\r\n` then moves one row too far, so every repaint
    /// scrolls the viewport — the reported "screen keeps drifting upward".
    /// No component should emit such a row (they pad/wrap to width), but a
    /// factory renderer, decorator or a width mis-measurement can; the write
    /// paths clamp as a guard instead of letting one bad row corrupt the
    /// whole frame.
    ///
    /// The guard also covers rows that FIT the model but not the terminal: a
    /// renderer that does not join grapheme clusters (Windows ConHost,
    /// measured on real ConPTY) spends extra cells on ZWJ/modifier sequences,
    /// so a row padded to the model's `width` wraps there and displaces every
    /// later write of the incremental diff by one row (PIR-TUI-036). Such
    /// rows lose only their trailing PADDING (never content), which keeps
    /// them inside the terminal's width.
    ///
    /// The guard measures a row at most twice, and an ASCII row only once.
    /// Both models count an ASCII code point as one cell (tab three), and
    /// [`ansi::terminal_safe_width`] first strips escapes with a superset of
    /// what [`ansi::visible_width`] skips, so on ASCII input
    /// `safe <= visible`. The branch above already returned when
    /// `visible > width`, hence an ASCII row that got here cannot have
    /// `safe > width`: the padding trim below could never fire for it. It is
    /// skipped outright — the dominant transcript row shape is styled ASCII,
    /// which used to pay a full `strip_ansi` + rescan per row per frame.
    pub(crate) fn clamp_row_width(line: &mut String, width: usize) -> bool {
        if width == 0 {
            let changed = !line.is_empty();
            line.clear();
            return changed;
        }
        // Image payload rows are escape-sequence framing, not text: their
        // visible width is meaningless here (upstream skips `isImageLine` in
        // the same clamp).
        if crate::terminal_image::is_image_line(line) {
            return false;
        }
        if ansi::visible_width(line.as_str()) > width {
            *line = ansi::truncate_to_width(line, width, "");
        }
        if line.is_ascii() {
            return false;
        }
        let safe = ansi::terminal_safe_width(line.as_str());
        if safe > width {
            let trailing = line.len() - line.trim_end_matches(' ').len();
            let drop = (safe - width).min(trailing);
            if drop > 0 {
                line.truncate(line.len() - drop);
                return true;
            }
            // No (or insufficient) trailing padding to sacrifice: the row
            // still wraps on a ConHost-style renderer and displaces every
            // later incremental write. Drop whole grapheme clusters until it
            // fits the terminal-safe measure (PIR-BIN-170). This is the last
            // resort — it can remove visible content, so it only runs for a
            // non-ASCII row that is already over the conservative measure.
            *line = ansi::truncate_to_terminal_safe_width(line, width, "");
            return true;
        }
        false
    }

    /// Publish a frame branch's written-row count to [`FrameWork::reset_rows`]
    /// (one relaxed add of the branch's locally counted rows).
    pub(crate) fn count_reset_rows(rows: u64) {
        FRAME_WORK.reset_rows.fetch_add(rows, Ordering::Relaxed);
    }

    /// Replace this frame's dirty-row stats with the row count a full-repaint
    /// branch actually wrote. `frame_lines` already published its assembled
    /// dirty set; the path override must adjust the process-wide counters by
    /// the difference (relaxed, saturated on the way down) and update the
    /// per-core snapshot.
    pub(crate) fn set_frame_dirty_stats(&mut self, rows: u64, ranges_merged: u64) {
        let previous_rows = self.last_frame_work.dirty_rows;
        let previous_merged = self.last_frame_work.dirty_ranges_merged;
        if rows >= previous_rows {
            FRAME_WORK
                .dirty_rows
                .fetch_add(rows - previous_rows, Ordering::Relaxed);
        } else {
            let delta = previous_rows - rows;
            let _ =
                FRAME_WORK
                    .dirty_rows
                    .try_update(Ordering::Relaxed, Ordering::Relaxed, |value| {
                        Some(value.saturating_sub(delta))
                    });
        }
        if ranges_merged >= previous_merged {
            FRAME_WORK
                .dirty_ranges_merged
                .fetch_add(ranges_merged - previous_merged, Ordering::Relaxed);
        } else {
            let delta = previous_merged - ranges_merged;
            let _ = FRAME_WORK.dirty_ranges_merged.try_update(
                Ordering::Relaxed,
                Ordering::Relaxed,
                |value| Some(value.saturating_sub(delta)),
            );
        }
        self.last_frame_work.dirty_rows = rows;
        self.last_frame_work.dirty_ranges_merged = ranges_merged;
    }

    /// Append the hardware-cursor sync for one written frame (upstream
    /// `positionHardwareCursor`, tui-main-screen.ts:624-655): the cursor is
    /// ALWAYS moved to the focused component's cell — the terminal's cursor
    /// is the IME candidate-window anchor even while it is hidden — and
    /// `showHardwareCursor` only decides whether it is left visible. Returns
    /// the buffer row the hard cursor ends on when the sync moved it —
    /// callers store that as `hardware_cursor_row`, keeping the next frame's
    /// relative moves anchored. `absolute` addresses the cell with CUP (the
    /// scrolled path, where the frame IS the screen and the written frame's
    /// end position is not tracked); otherwise a relative move from
    /// `from_row` is used.
    ///
    /// This is load-bearing for Windows IME: when the cursor is merely
    /// hidden and never positioned, the terminal anchors the candidate
    /// window at the last byte the frame wrote (the footer's end), and any
    /// cursor movement the IME/terminal performs leaves `hardware_cursor_row`
    /// stale — the next frame's relative moves then start from the wrong
    /// row.
    pub(crate) fn append_cursor_sync(
        &mut self,
        out: &mut String,
        from_row: usize,
        total_lines: usize,
        viewport_top: usize,
        absolute: bool,
    ) -> Option<usize> {
        if let Some((row_in_dock, col)) = self.dock_cursor_cell.as_ref().and_then(|cell| {
            *cell
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
        }) {
            // The dock bottoms out the frame; its rows start at
            // `total - dock_height`. Clamp into the written frame (a
            // stale dock height on the first frame must not address a
            // row that was never painted).
            let dock = self.dock_height.min(total_lines);
            let target = (total_lines.saturating_sub(dock) + row_in_dock)
                .min(total_lines.saturating_sub(1))
                .max(viewport_top.min(total_lines.saturating_sub(1)));
            if absolute {
                out.push_str(&format!("\x1b[{};{}H", target + 1, col + 1));
            } else {
                let delta = target as isize - from_row as isize;
                if delta > 0 {
                    out.push_str(&format!("\x1b[{delta}B"));
                } else if delta < 0 {
                    out.push_str(&format!("\x1b[{}A", -delta));
                }
                out.push_str(&format!("\x1b[{}G", col + 1));
            }
            if self.show_hardware_cursor {
                if !self.cursor_visible {
                    out.push_str("\x1b[?25h");
                    self.cursor_visible = true;
                }
            } else if self.cursor_visible {
                out.push_str("\x1b[?25l");
                self.cursor_visible = false;
            }
            return Some(target);
        }
        if self.cursor_visible {
            out.push_str("\x1b[?25l");
            self.cursor_visible = false;
        }
        None
    }
}
