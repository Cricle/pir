use super::*;

/// Upstream `ScrollView.scrollBy(lines)`: move `delta` rows (positive = toward
/// the end, upstream's sign), clamp to `[0, maxScrollTop]`, re-enable follow at
/// the end, and return the leftover delta the view could not consume — the
/// amount the wheel chain offers to the next view out.
///
/// `delta` is `i64`: the keyboard jumps pass `isize::MAX / 4` as a
/// "scroll all the way" sentinel (upstream's `Number.MAX_SAFE_INTEGER`
/// equivalent), which must survive the trip.
pub fn scroll_view_scroll_by(view: &mut WheelScrollView, delta: i64) -> i64 {
    if delta == 0 {
        return 0;
    }
    let start = view.scroll_top as i64;
    let max = view.max_scroll_top.min(i64::MAX as usize) as i64;
    let next = start.saturating_add(delta).clamp(0, max);
    let moved = next - start;
    view.scroll_top = next as usize;
    view.following = view.follow_end && next == max;
    view.follow_suppressed_at_end = false;
    delta - moved
}

/// Upstream `ScrollView.scrollTo(top, { disableFollow })`: clamp the target,
/// clear a search pin, and re-enable follow only when the target reaches the
/// end and `disable_follow` did not pin it there (`followSuppressedAtEnd`).
pub fn scroll_view_scroll_to(view: &mut WheelScrollView, scroll_top: usize, disable_follow: bool) {
    let max = view.max_scroll_top;
    let next = scroll_top.min(max);
    let suppressed = disable_follow && next == max;
    view.scroll_top = next;
    view.following = !suppressed && view.follow_end && next == max;
    view.follow_suppressed_at_end = suppressed;
}

/// Upstream `ScrollView.updateLayout(contentHeight, viewportHeight)`: a
/// following view re-anchors at the end, a pinned one keeps its rows (clamped
/// to the new bounds), landing at the end resumes follow unless pinned.
pub fn scroll_view_update_layout(
    view: &mut WheelScrollView,
    content_height: usize,
    viewport_height: usize,
) {
    let max = content_height.saturating_sub(viewport_height);
    view.max_scroll_top = max;
    view.scroll_top = if view.following {
        max
    } else {
        view.scroll_top.min(max)
    };
    if view.scroll_top < max {
        view.follow_suppressed_at_end = false;
    }
    if view.follow_end && view.scroll_top == max && !view.follow_suppressed_at_end {
        view.following = true;
    }
}

/// Upstream `TuiAltScreen.routeWheel`: hand one wheel gesture to the
/// scrollables under the pointer, innermost first (upstream
/// `getScrollViewsAt` order). Each view takes what it can and chains the
/// leftover outward, unless it is [`Overscroll::Contain`], which stops the
/// chain. A leftover the chain did not hand to the primary — including every
/// wheel outside it, e.g. over the dock — then goes to `views[primary]`
/// (upstream `if (remaining !== 0 && !seen.has(primary)) primary.scrollBy(...)`),
/// so the transcript keeps taking wheel input anywhere on the screen.
///
/// Returns the delta still unclaimed after the primary fallback.
pub fn route_wheel(views: &mut [WheelScrollView], primary: usize, delta: i64) -> i64 {
    let mut remaining = delta;
    let mut visited_primary = false;
    for (index, view) in views.iter_mut().enumerate() {
        if !view.hit {
            continue;
        }
        if index == primary {
            visited_primary = true;
        }
        remaining = scroll_view_scroll_by(view, remaining);
        if remaining == 0 || view.overscroll == Overscroll::Contain {
            break;
        }
    }
    if remaining != 0 && !visited_primary {
        if let Some(view) = views.get_mut(primary) {
            remaining = scroll_view_scroll_by(view, remaining);
        }
    }
    remaining
}
