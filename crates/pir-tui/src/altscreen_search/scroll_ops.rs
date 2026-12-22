use super::*;

/// The fullscreen transcript as a [`WheelScrollView`], converted from the
/// viewport's inverted offset-from-end (`offset == 0` = at the end):
/// `scrollTop = maxScrollTop - offset`. `hit` is whether the pointer is inside
/// the transcript's rows (upstream `getScrollViewsAt`); the transcript is
/// `follow: "end"` (`chat-viewport.ts:24`).
fn transcript_scroll_view(
    core: &TuiCore,
    geometry: &ViewportGeometry,
    hit: bool,
) -> WheelScrollView {
    let offset = core.scroll_offset().min(geometry.max_offset);
    WheelScrollView {
        overscroll: Overscroll::Chain,
        hit,
        scroll_top: geometry.max_offset.saturating_sub(offset),
        max_scroll_top: geometry.max_offset,
        follow_end: true,
        following: core.is_following(),
        follow_suppressed_at_end: core.follow_suppressed(),
    }
}

/// Write a routed [`WheelScrollView`] back into the viewport (upstream
/// `ScrollView` state → inverted offset + search pin).
fn store_transcript_scroll_view(
    core: &mut TuiCore,
    geometry: &ViewportGeometry,
    view: &WheelScrollView,
) {
    let offset = geometry
        .max_offset
        .saturating_sub(view.scroll_top.min(geometry.max_offset));
    core.scroll_to(offset, view.follow_suppressed_at_end);
}

pub(crate) fn scroll_by(
    core: &mut TuiCore,
    state: &mut AltScreenState,
    dock_height: usize,
    delta: isize,
) {
    let rows = core.rows().max(1);
    let geometry = viewport_geometry(core.frame_buffer_length(), dock_height, rows);
    // The keyboard viewport keys always drive the primary transcript
    // (upstream `TuiAltScreen.scrollBy` → primary `scrollBy`), not the chain.
    // `delta` is in the viewport's offset-from-end units (positive = earlier
    // content, the sign every call site uses); upstream's `scrollBy` counts
    // toward the end.
    let mut view = transcript_scroll_view(core, &geometry, true);
    scroll_view_scroll_by(&mut view, -(delta as i64));
    store_transcript_scroll_view(core, &geometry, &view);
    state.scrollbar_linger = Some(Instant::now());
    // A keyboard scroll is `ScrollView.scrollBy`/`scrollToEnd`: the search pin
    // is cleared (upstream `scrollBy` resets `followSuppressedAtEnd` even with
    // no movement).
    state.follow_pinned_at_end = false;
}

/// Route one wheel gesture at `pointer_row` through the fullscreen scroll
/// chain (upstream `routeWheel`). The fullscreen layout has exactly one
/// scrollable — the transcript (`chat-viewport.ts` wraps the document in a
/// single `ScrollView` above the dock) — so the chain is `[transcript]` while
/// the pointer is inside the transcript's rows and empty otherwise; an empty
/// chain hands the whole delta to the transcript through upstream's primary
/// fallback, which is why a wheel over the dock (or an overlay) still scrolls
/// the transcript (D18). Returns the delta nothing claimed.
pub(crate) fn route_wheel_event(
    core: &mut TuiCore,
    state: &mut AltScreenState,
    dock_height: usize,
    rows: usize,
    pointer_row: usize,
    delta: i64,
) -> i64 {
    let geometry = viewport_geometry(core.frame_buffer_length(), dock_height, rows);
    // The transcript spans the full width, so row containment is the whole
    // `getScrollViewsAt` test here (the dock is the only other region).
    let dock = dock_height.min(rows.saturating_sub(1));
    let transcript_rows = rows.saturating_sub(dock);
    let mut views = [transcript_scroll_view(
        core,
        &geometry,
        pointer_row < transcript_rows,
    )];
    let remaining = route_wheel(&mut views, 0, delta);
    store_transcript_scroll_view(core, &geometry, &views[0]);
    state.scrollbar_linger = Some(Instant::now());
    // `ScrollView.scrollBy` clears `followSuppressedAtEnd` on every gesture.
    state.follow_pinned_at_end = false;
    remaining
}

pub(crate) fn scroll_to_match(core: &mut TuiCore, state: &mut AltScreenState, dock_height: usize) {
    let trace = crate::search_trace::Timer::new();
    let Some(segment) = state
        .search
        .selected_match()
        .and_then(|m| m.segments.first())
    else {
        return;
    };
    let match_row = segment.row;
    let rows = core.rows().max(1);
    let dock = dock_height.min(rows.saturating_sub(1));
    let viewport_h = rows.saturating_sub(dock).max(1);
    let frame_len = core.frame_buffer_length();
    let transcript_end = frame_len.saturating_sub(dock_height.min(frame_len));
    // Reveal the match one third of a viewport from the top (upstream
    // `refreshSearch` reveal: `firstSegment.row - viewportHeight / 3`).
    let top = segment
        .row
        .saturating_sub(viewport_h / 3)
        .min(transcript_end.saturating_sub(1));
    let offset = transcript_end
        .saturating_sub(top)
        .saturating_sub(viewport_h)
        .min(max_scroll_offset(frame_len, dock_height, rows));
    // Upstream `refreshSearch`: `scrollView.scrollTo(target, { disableFollow:
    // true })` — the reveal pins the view even when the target *is* the
    // content end (a match already visible at the bottom), so streaming rows
    // grow below the window until a scroll toward the end resumes follow.
    core.scroll_to(offset, true);
    // Remember that the search owns the viewport's position: a query edit
    // that later leaves zero matches returns to the pre-search origin
    // (`SearchState::restore_origin`).
    state.search.revealed = true;
    // The decorator cannot see the pin (the follow path hands it
    // `scroll_offset: 0`), so it is mirrored into the shared state for the
    // jump-to-end indicator.
    state.follow_pinned_at_end = core.follow_suppressed();
    // Note: `scrollbar_linger` is intentionally not set — a search jump is not
    // a scroll gesture (upstream sets `disableFollow` only).
    trace.log(
        "scroll_to_match",
        &[
            ("row", match_row as u128),
            ("top", top as u128),
            ("offset", offset as u128),
            ("frame", frame_len as u128),
        ],
    );
}

// ---------------------------------------------------------------------------
// Semantic prompt navigation (upstream `tui.altScreen.previousPrompt` /
// `nextPrompt` → `tui-alt-screen.ts:506-517 scrollToPrompt`)
// ---------------------------------------------------------------------------
