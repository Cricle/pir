/// P1-2 (pure; regression-tested): the scrolled-render scroll offset after
/// compensating for transcript growth. `scroll_offset` is an offset from
/// the frame end, so a viewport scrolled into history would slide down as
/// streaming appends rows (upstream alt-screen keeps an absolute
/// `scrollTop` and disables follow instead). While the viewport is
/// scrolled (`offset > 0`), the offset grows by the transcript's growth
/// since the previous frame — the window start stays pinned to the same
/// content rows. Follow mode (`offset == 0`) keeps following the end, and
/// the result clamps to `max`, the largest in-bounds offset for the new
/// transcript (the render path's clamp fallback).
pub fn compensated_scroll_offset(
    offset: usize,
    last_transcript_end: Option<usize>,
    transcript_end: usize,
    max: usize,
) -> usize {
    if offset == 0 {
        return 0;
    }
    pinned_scroll_offset(offset, last_transcript_end, transcript_end, max)
}

/// Growth compensation for a viewport that is NOT following (upstream
/// `ScrollView.updateLayout`'s clamp over a non-following `scrollTop`): the
/// offset grows by the transcript's growth since the previous frame so the
/// window keeps the same content rows, then clamps to `max`.
///
/// [`compensated_scroll_offset`] short-circuits at `offset == 0` because
/// that is the follow position; a view held at the end by a search reveal
/// (`followSuppressedAtEnd`) is at offset 0 *without* following, so its
/// growth must pin it exactly like a scrolled view — that is what this entry
/// point is for.
pub fn pinned_scroll_offset(
    offset: usize,
    last_transcript_end: Option<usize>,
    transcript_end: usize,
    max: usize,
) -> usize {
    let grown = match last_transcript_end {
        Some(previous) => offset.saturating_add(transcript_end.saturating_sub(previous)),
        None => offset,
    };
    grown.min(max)
}

/// Pure row-diff for the scrolled render path: indices of `painted` rows
/// whose content differs from the previous frame's row at the same position.
/// Frames of different row counts (or against an empty previous frame) are
/// not diffable — every painted row counts as changed. Exercised by
/// `tests/optimization_parity.rs` and `tests/render_diff.rs`.
pub fn scrolled_changed_rows(previous: &[String], painted: &[String]) -> Vec<usize> {
    if previous.len() != painted.len() {
        return (0..painted.len()).collect();
    }
    previous
        .iter()
        .zip(painted.iter())
        .enumerate()
        .filter_map(|(row, (old, new))| (old != new).then_some(row))
        .collect()
}

/// Pure output-buffer builder for the scrolled render path's diff branch
/// (upstream tui-alt-screen.ts doRender per-row rewrite): rewrite each
/// changed row with absolute addressing (`ESC[{row};1H` + clear-line), then
/// unconditionally rewrite the last row so the frame ends in exactly the
/// full-repaint end state — the cursor sits just after the last row's
/// content, keeping `stop()`'s relative cursor move anchored (rewriting an
/// unchanged last row is a visual no-op). Byte-for-byte identical to the
/// inline writer this extracts; exercised by `tests/render_diff.rs`.
pub fn scrolled_diff_output(painted: &[String], changed: &[usize]) -> String {
    // Rows are written with `write!` into the output buffer: the per-row
    // address prefix used to be a `format!` temporary (one `String`
    // allocation and drop per changed row per frame) even though the bytes are
    // identical.
    use std::fmt::Write as _;
    let mut out = String::from("\x1b[?2026h");
    for &row in changed {
        if let Some(line) = painted.get(row) {
            let _ = write!(out, "\x1b[{};1H\x1b[2K", row + 1);
            out.push_str(line);
        }
    }
    if let Some(last) = painted.len().checked_sub(1) {
        let _ = write!(out, "\x1b[{};1H\x1b[2K", last + 1);
        out.push_str(&painted[last]);
    }
    out.push_str("\x1b[?2026l");
    out
}

/// Pure output-buffer builder for the scrolled render path's row-count-only
/// repaint branch: home the cursor and rewrite every viewport row with
/// absolute clear-line writes, WITHOUT the `2J` screen clear.
///
/// A pure height change (the streaming window growing one row at a time) must
/// end in the same screen state as a clear+repaint without the visible
/// flash; rewriting every row from home does that. `height` rows are always
/// written so a window that shrank leaves no stale row under it.
pub fn scrolled_repaint_output(painted: &[String], height: usize) -> String {
    let mut out = String::from("\x1b[?2026h\x1b[H");
    for index in 0..height {
        if index > 0 {
            out.push_str("\r\n");
        }
        out.push_str("\x1b[2K");
        if let Some(line) = painted.get(index) {
            out.push_str(line);
        }
    }
    out.push_str("\x1b[?2026l");
    out
}

/// Pure output-buffer builder for the scrolled render path's full-repaint
/// branch (non-diffable frames: first scrolled frame, resize, invalidate,
/// follow-mode frames whose buffer does not line up with the screen):
/// clear + home, then every window row. Byte-for-byte identical to the
/// inline writer this extracts; exercised by `tests/render_diff.rs`.
pub fn scrolled_full_output(painted: &[String]) -> String {
    let mut out = String::from("\x1b[?2026h\x1b[2J\x1b[H");
    for (index, line) in painted.iter().enumerate() {
        if index > 0 {
            out.push_str("\r\n");
        }
        out.push_str("\x1b[2K");
        out.push_str(line);
    }
    out.push_str("\x1b[?2026l");
    out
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

/// Transcript viewport geometry for one frame (upstream `ScrollView`'s
/// `contentHeight`/`viewportHeight` pair plus the largest in-bounds
/// `scrollTop`). THE single dock/transcript definition: the follow render
/// path, the scrolled render path, the follow mouse-layout publisher and the
/// scroll math all consume this function.
pub fn viewport_geometry(frame_len: usize, dock_height: usize, rows: usize) -> ViewportGeometry {
    let dock = dock_height.min(frame_len).min(rows.saturating_sub(1));
    let transcript_end = frame_len.saturating_sub(dock);
    let viewport_height = rows.saturating_sub(dock).max(1);
    ViewportGeometry {
        transcript_end,
        viewport_height,
        max_offset: transcript_end.saturating_sub(viewport_height),
    }
}

/// Clamp the scroll offset so the viewport stays inside the transcript.
pub fn max_scroll_offset(frame_len: usize, dock_height: usize, rows: usize) -> usize {
    viewport_geometry(frame_len, dock_height, rows).max_offset
}

#[cfg(test)]
mod viewport_geometry_tests {
    use super::viewport_geometry;

    /// Dock anchoring uses ONE definition for the follow path, the scrolled
    /// path and the scroll math. Pin its invariants at the round-4 probe
    /// sizes: the dock starts exactly at `transcript_end`, the transcript is
    /// never squeezed to zero visible rows, and `max_offset` is
    /// `contentHeight - viewportHeight`.
    #[test]
    fn dock_anchoring_is_one_definition_at_round4_sizes() {
        for (rows, dock) in [
            (40usize, 1usize),
            (40, 8),
            (24, 3),
            (15, 3),
            (10, 2),
            (5, 1),
        ] {
            for frame_len in [0usize, 1, 3, dock, rows - 1, rows, rows + 25, 200] {
                let geometry = viewport_geometry(frame_len, dock, rows);
                let dock_eff = dock.min(frame_len).min(rows - 1);
                assert_eq!(
                    geometry.transcript_end + dock_eff,
                    frame_len,
                    "rows={rows} dock={dock} len={frame_len}"
                );
                assert!(geometry.viewport_height >= 1);
                assert_eq!(
                    geometry.max_offset,
                    geometry
                        .transcript_end
                        .saturating_sub(geometry.viewport_height)
                );
                // The painted dock rows are the last `dock_eff` frame rows and
                // never overlap the transcript viewport.
                assert!(geometry.transcript_end <= frame_len);
            }
        }
    }
}
