use super::*;

/// The platform half of [`is_right_click_paste`] (upstream's
/// `process.platform !== "win32"` / `TERM_PROGRAM === "vscode"` checks).
pub fn right_click_paste_enabled(windows: bool, term_program: Option<&str>) -> bool {
    windows && !term_program.is_some_and(|program| program.eq_ignore_ascii_case("vscode"))
}

/// Upstream `updateScrollbarHover(x, y, includeHiddenAuto = true)`: the
/// pointer's track hit → [`AltScreenState::set_scrollbar_hover`]. Returns
/// whether the hover changed (repaint needed).
pub(crate) fn update_scrollbar_hover(
    state: &mut AltScreenState,
    config: &AltScreenConfig,
    clip: &ClipGeometry,
    width: usize,
    event: &MouseEvent,
    transient: bool,
) -> bool {
    if state.overlay_focus {
        return state.set_scrollbar_hover(false);
    }
    let hit = scrollbar_geometry(*clip, width, config.scrollbar, true, transient).is_some_and(
        |geometry| {
            let row = event.row as usize;
            event.column as usize == geometry.column
                && row >= geometry.track_top
                && row < geometry.track_top + geometry.track_height
        },
    );
    state.set_scrollbar_hover(hit)
}

/// Upstream `scrollScrollbarToPointer`: map the pointer row to a thumb offset
/// with the grab offset, then `ScrollView.scrollTo(scrollTop)` — without
/// `disableFollow`, so landing on the end resumes follow; the transient bar is
/// marked when the view actually moved.
pub(crate) fn scroll_scrollbar_to_pointer(
    core: &mut TuiCore,
    state: &mut AltScreenState,
    geometry: &ScrollbarGeometry,
    pointer_row: usize,
    grab_offset: usize,
) {
    let max_thumb_offset = geometry.track_height.saturating_sub(geometry.thumb_height);
    let relative = pointer_row as i64 - geometry.track_top as i64 - grab_offset as i64;
    let thumb_offset = relative.clamp(0, max_thumb_offset as i64) as usize;
    let scroll_top = if max_thumb_offset == 0 {
        0
    } else {
        ((thumb_offset as f64 / max_thumb_offset as f64) * geometry.max_scroll_top as f64).round()
            as usize
    };
    let offset = geometry
        .max_scroll_top
        .saturating_sub(scroll_top.min(geometry.max_scroll_top));
    let moved = offset != core.scroll_offset() || core.follow_suppressed();
    core.set_scroll_offset(offset);
    state.follow_pinned_at_end = false;
    if moved {
        state.scrollbar_linger = Some(Instant::now());
    }
}

/// The OSC 8 hyperlink under a pointer position (upstream
/// `getOsc8LinkAtColumn(this.previousScreen[clamp(y)] ?? "", clamp(x))`).
///
/// The screen row resolves through [`TuiCore::screen_row_to_buffer_row`] — the
/// same mapping the selection coordinates use — and a row the last frame did
/// not paint at all answers `None` (upstream's `previousScreen[y] ?? ""`).
/// The column is clamped into the terminal like [`mouse_point`]'s, and the
/// line is the undecorated frame line the row shows (see the module header's
/// deviation note: pir's decorations preserve OSC 8 runs, and this keeps the
/// lookup on the selection's line corpus).
pub(crate) fn osc8_link_at_point(core: &TuiCore, event: &MouseEvent) -> Option<String> {
    let row = core.screen_row_to_buffer_row(event.row as usize)?;
    let column = (event.column as usize).min(core.columns().max(1).saturating_sub(1));
    let line = core.last_frame_lines().get(row)?;
    osc8_link_at_column(line, column)
}

/// Screen point → absolute buffer point through the last frame's painted
/// layout ([`TuiCore::screen_row_to_buffer_row`]): transcript rows resolve
/// through the painted window, and the dock rows (editor, footer, open
/// dialog/selector) resolve to their own buffer rows — a drag over "the
/// content below the transcript" selects exactly the line on screen. A row
/// below the painted content clamps to the last buffer row (dragging out of
/// the frame selects to its end).
pub(crate) fn mouse_point(event: &MouseEvent, core: &TuiCore) -> (usize, usize) {
    let frame_len = core.frame_buffer_length();
    let row = core
        .screen_row_to_buffer_row(event.row as usize)
        .unwrap_or_else(|| frame_len.saturating_sub(1));
    let col = (event.column as usize).min(core.columns().max(1).saturating_sub(1));
    (row, col)
}

pub(crate) fn order_span(a: (usize, usize), b: (usize, usize)) -> SelectionSpan {
    if (a.0, a.1) <= (b.0, b.1) {
        SelectionSpan { start: a, end: b }
    } else {
        SelectionSpan { start: b, end: a }
    }
}

pub(crate) fn now_millis() -> u64 {
    use std::time::SystemTime;
    SystemTime::now()
        .duration_since(SystemTime::UNIX_EPOCH)
        .map(|elapsed| elapsed.as_millis() as u64)
        .unwrap_or(0)
}

/// Build the wheel accelerator from the parsed `fullscreenWheelScrollLines`
/// setting (`None` = unset/"auto"; upstream default is `"auto"`).
pub fn wheel_from_setting(setting: Option<u32>) -> WheelScrollAccelerator {
    match setting {
        Some(lines) => WheelScrollAccelerator::new(WheelScrollLines::Lines(lines)),
        None => WheelScrollAccelerator::new(WheelScrollLines::Auto),
    }
}
