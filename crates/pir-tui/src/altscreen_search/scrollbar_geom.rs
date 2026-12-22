use super::*;

/// [`ClipGeometry`] of the last painted frame (upstream the layout pass's
/// `getScrollViewBox`): `TuiCore::painted_layout` already resolves the
/// follow/windowed split into the transcript window's rows and its top row.
pub fn clip_geometry(layout: &PaintedLayout) -> ClipGeometry {
    ClipGeometry {
        clip_height: layout.window_len,
        content_height: layout.transcript_end,
        scroll_top: layout.window_start,
    }
}

/// The follow path's SCREEN top row — the frame line drawn at screen row 0 —
/// from the decorator's inputs.
///
/// `TuiCore::render` hands the decorator the PREVIOUS frame's viewport top
/// (`FrameDecorateContext::visible_top`), which
/// `TuiCore::invalidate_frame` clears to 0 for one full repaint — and that is
/// exactly what `TuiCore::scroll_to(0, …)` runs on every return from a
/// scrolled view, i.e. after the search reveal's `disableFollow` pin, the
/// scrollbar/indicator jump to the bottom and the `/clear`-style resets. The
/// zero is right for the DIFF (a full repaint decorates every row) but wrong
/// for the screen geometry: a frame taller than the terminal stays
/// bottom-anchored, so its screen top is `frame_len - screen_rows`.
///
/// `screen_rows` is the terminal height the interaction layer last saw
/// ([`AltScreenState`]'s hint, refreshed by every routed key/mouse event and by
/// every painted frame); `0` means "not known yet" (a session's first frame)
/// and the ctx value is kept — the pre-existing first-frame behavior.
pub fn follow_screen_top(visible_top: usize, frame_len: usize, screen_rows: usize) -> usize {
    if visible_top > 0 || screen_rows == 0 || frame_len <= screen_rows {
        visible_top
    } else {
        frame_len - screen_rows
    }
}

/// Upstream `layout.ts getScrollbarGeometry(box, includeHiddenAuto)` over the
/// transcript clip. `None` when the mode never paints a bar (`"hidden"`), when
/// the content fits the clip, or when an `"auto"` bar is currently hidden and
/// `include_hidden_auto` is false; the `"auto"` transience itself is the
/// caller's [`AltScreenState`] linger (`markScrollbarActivity`'s
/// `transientScrollbarVisible`). The press and hover hit-tests both pass
/// `true` (see [`handle_mouse_event_route`]); paint passes `false`.
pub fn scrollbar_geometry(
    clip: ClipGeometry,
    width: usize,
    mode: ScrollbarMode,
    include_hidden_auto: bool,
    transient_visible: bool,
) -> Option<ScrollbarGeometry> {
    if width == 0 || clip.clip_height == 0 {
        return None;
    }
    let track_height = clip.clip_height;
    let content_height = clip.content_height;
    let visible = match mode {
        ScrollbarMode::Hidden => false,
        // Upstream `isScrollbarVisible`: `"always"` paints whenever the
        // viewport has rows; `"auto"` needs overflow plus the transient flag.
        ScrollbarMode::Always => true,
        ScrollbarMode::Auto => content_height > track_height && transient_visible,
    };
    let can_reveal_hidden_auto =
        include_hidden_auto && mode == ScrollbarMode::Auto && content_height > track_height;
    if !visible && !can_reveal_hidden_auto {
        return None;
    }
    let min_thumb = track_height.min(2);
    let thumb_height = if content_height <= track_height {
        track_height
    } else {
        min_thumb
            .max(track_height.min(
                (track_height.saturating_mul(track_height) as f64 / content_height as f64).round()
                    as usize,
            ))
            .min(track_height)
    };
    let max_scroll_top = content_height.saturating_sub(track_height);
    let max_thumb_offset = track_height - thumb_height;
    let thumb_top = if max_scroll_top == 0 {
        0
    } else {
        ((clip.scroll_top.min(max_scroll_top) as f64 / max_scroll_top as f64)
            * max_thumb_offset as f64)
            .round() as usize
    }
    .min(max_thumb_offset);
    Some(ScrollbarGeometry {
        column: width - 1,
        track_top: 0,
        track_height,
        thumb_top,
        thumb_height,
        max_scroll_top,
        visible,
    })
}

/// The jump-to-end indicator's painted rect (upstream
/// `compositeScrollToEndIndicator` + `scrollToEndIndicatorRect`): the
/// transcript clip's LAST screen row, centered over the clip width, truncated
/// at the scrollbar's column when the bar is painted so the label never covers
/// or captures the bar (upstream regression #9136).
///
/// `label_width` is the label's visible width BEFORE truncation — upstream
/// centers the untruncated label and only then clamps it to the free width.
pub fn scroll_to_end_indicator_rect(
    clip: ClipGeometry,
    width: usize,
    scrollbar_column: Option<usize>,
    label_width: usize,
) -> Option<TextRect> {
    if clip.clip_height == 0 || width == 0 {
        return None;
    }
    let label_width = label_width.min(width);
    let column = (width - label_width) / 2;
    let right_edge = scrollbar_column.unwrap_or(width);
    let text_width = label_width.min(right_edge.saturating_sub(column));
    if text_width == 0 {
        return None;
    }
    Some(TextRect {
        row: clip.clip_height - 1,
        column,
        width: text_width,
    })
}
