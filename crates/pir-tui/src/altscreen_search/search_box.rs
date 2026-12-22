use super::*;

/// Lay out the search box for a terminal `width` (upstream's overlay options:
/// `anchor: "top-right"`, `width: "40%"`, `minWidth: 32`, `margin: 1`).
/// `None` when the terminal cannot hold the box at all.
pub fn search_box_layout(width: usize) -> Option<SearchBoxLayout> {
    if width == 0 {
        return None;
    }
    let available = width.saturating_sub(SEARCH_BOX_MARGIN * 2);
    let box_width = (width * SEARCH_BOX_WIDTH_PERCENT / 100)
        .max(SEARCH_BOX_MIN_WIDTH)
        .min(available);
    if box_width < SEARCH_BOX_MIN_PAINT_WIDTH {
        return None;
    }
    let inner = box_width - 2;
    let left = width - SEARCH_BOX_MARGIN - box_width;
    let mut previous_label = format!(
        "{SEARCH_PREVIOUS_ARROW} {}",
        super::button_key_text("tui.altScreen.searchPrevious")
    );
    let mut next_label = format!(
        "{SEARCH_NEXT_ARROW} {}",
        super::button_key_text("tui.altScreen.searchNext")
    );
    let mut separator = " \u{b7} ".to_string();
    let outer_gap = 1;
    let available_controls = inner.saturating_sub(outer_gap * 2 + 1);
    let mut controls = ansi::visible_width(&previous_label)
        + ansi::visible_width(&separator)
        + ansi::visible_width(&next_label);
    if controls > available_controls {
        // Too narrow for the key labels: the bare arrows and a single space.
        previous_label = SEARCH_PREVIOUS_ARROW.to_string();
        next_label = SEARCH_NEXT_ARROW.to_string();
        separator = " ".to_string();
        controls = 3;
    }
    let show_buttons = controls <= available_controls;
    if !show_buttons {
        return Some(SearchBoxLayout {
            top: SEARCH_BOX_MARGIN,
            left,
            width: box_width,
            inner,
            previous_label: None,
            next_label: None,
            separator,
            left_rule: inner,
            right_rule: 0,
            previous: (0, 0),
            next: (0, 0),
        });
    }
    let right_rule = usize::from(inner > controls + outer_gap * 2);
    let left_rule = inner.saturating_sub(controls + outer_gap * 2 + right_rule);
    let previous_start = 1 + left_rule + outer_gap;
    let previous_end = previous_start + ansi::visible_width(&previous_label);
    let next_start = previous_end + ansi::visible_width(&separator);
    let next_end = next_start + ansi::visible_width(&next_label);
    Some(SearchBoxLayout {
        top: SEARCH_BOX_MARGIN,
        left,
        width: box_width,
        inner,
        previous_label: Some(previous_label),
        next_label: Some(next_label),
        separator,
        left_rule,
        right_rule,
        previous: (left + previous_start, left + previous_end),
        next: (left + next_start, left + next_end),
    })
}

/// Upstream `getSearchNavigationDirectionAt` +
/// `AltScreenSearchComponent.getNavigationDirectionAt`: the buttons live on
/// the box's bottom rule (the component's third row), so only a pointer there
/// can hover or click them.
pub fn search_navigation_direction_at(
    layout: &SearchBoxLayout,
    row: usize,
    column: usize,
) -> Option<SearchNav> {
    if row != layout.top + 2 {
        return None;
    }
    if layout.previous_label.is_some() && column >= layout.previous.0 && column < layout.previous.1
    {
        return Some(SearchNav::Previous);
    }
    if layout.next_label.is_some() && column >= layout.next.0 && column < layout.next.1 {
        return Some(SearchNav::Next);
    }
    None
}

impl SelectionSpan {
    pub(crate) fn is_empty(&self) -> bool {
        self.start == self.end
    }
}

impl AltScreenState {
    /// Show a transient message (upstream `TuiAltScreen.flash` /
    /// `AltScreenFlashContainer.flash`).
    pub fn flash(&mut self, message: impl Into<String>, duration: Duration) {
        self.flash = Some((message.into(), Instant::now(), duration));
    }

    /// Install the live keybinding map the viewport router resolves against
    /// (W11-C). A `tui.altScreen.*` settings override then applies to the
    /// routed action instead of being ignored.
    pub fn set_keybindings(&mut self, keybindings: crate::keybindings::Keybindings) {
        self.keybindings = Some(keybindings);
    }

    /// The installed keybinding map, if any (test/render seam).
    pub fn keybindings(&self) -> Option<&crate::keybindings::Keybindings> {
        self.keybindings.as_ref()
    }

    /// Does `key` trigger the `tui.altScreen.*` id `id`?
    ///
    /// Resolution order (W11-C): the live map's SETTINGS override for the id
    /// (an explicit override, including the empty list, REPLACES the default
    /// — upstream `KeybindingsManager.rebuild`'s `userKeys === undefined ?
    /// defaultKeys : normalizeKeys(userKeys)`) → the platform-resolved
    /// coding-agent defaults (`config/keybindings.rs`, which carries the
    /// Windows variants of `search` / `previousPrompt` / `nextPrompt`) → the
    /// upstream-verbatim tui-package rows in [`ALT_SCREEN_KEYBINDINGS`]. The
    /// platform-branched prompt/search ids therefore need no hardcoded shape
    /// check in the router: their resolved default already runs through here.
    pub fn matches_alt_key(&self, id: &str, key: &KeyEvent) -> bool {
        self.alt_key_combos(id)
            .is_some_and(|combos| combos.iter().any(|combo| combo.matches(key)))
    }

    /// [`AltScreenState::matches_alt_key`] with SHIFT compared exactly, even
    /// for letter keys.
    ///
    /// Upstream `matchesKey` requires a chord's full modifier set: in a
    /// kitty/modifyOtherKeys sequence `ctrl+shift+g` carries SHIFT, so it
    /// matches `ctrl+shift+g` and NOT `ctrl+g` (`keys.ts`: the `modifier ===
    /// MODIFIERS.ctrl` branch). [`KeyCombo::matches`] is deliberately lenient
    /// for ASCII letters instead, because legacy terminals do not report
    /// SHIFT on ctrl/alt chords — under it `ctrl+g` and `ctrl+shift+g` are
    /// both "ctrl + g". The router tries this exact pass FIRST, so a terminal
    /// that does report SHIFT keeps the two chords distinct, then falls back
    /// to the lenient rule for the legacy case (where upstream too resolves
    /// ctrl+shift+g to the `ctrl+g` binding).
    pub(crate) fn matches_alt_key_exact(&self, id: &str, key: &KeyEvent) -> bool {
        self.alt_key_combos(id).is_some_and(|combos| {
            combos.iter().any(|combo| {
                combo.code == key.code
                    && combo.ctrl == key.modifiers.contains(KeyModifiers::CONTROL)
                    && combo.alt == key.modifiers.contains(KeyModifiers::ALT)
                    && combo.shift == key.modifiers.contains(KeyModifiers::SHIFT)
            })
        })
    }

    /// The resolved chords for one `tui.altScreen.*` id (the resolution order
    /// [`AltScreenState::matches_alt_key`] documents): the live map's
    /// SETTINGS override → the platform-resolved coding-agent defaults → the
    /// upstream-verbatim rows in [`ALT_SCREEN_KEYBINDINGS`]. `None` when no
    /// layer binds the id.
    fn alt_key_combos(&self, id: &str) -> Option<Vec<crate::keybindings::KeyCombo>> {
        if let Some(overridden) = self
            .keybindings
            .as_ref()
            .and_then(|bindings| bindings.alt_id_combos(id))
        {
            return Some(overridden);
        }
        if let Some(combos) = pir_core::config::keybindings::default_keys_for(id) {
            return Some(
                combos
                    .iter()
                    .filter_map(|spec| crate::keybindings::parse_key(spec))
                    .collect(),
            );
        }
        alt_screen_default_keys(id).map(|keys| {
            keys.iter()
                .filter_map(|spec| crate::keybindings::parse_key(spec))
                .collect()
        })
    }

    /// The half-page delta the router last used (`None` before the first
    /// half-page key, or when the caller pins one through
    /// [`AltScreenState::set_half_page_step`]).
    pub fn half_page_step(&self) -> Option<usize> {
        self.half_page_step
    }

    /// Pin the half-page delta (test seam for hosts without a rendered
    /// viewport).
    pub fn set_half_page_step(&mut self, step: Option<usize>) {
        self.half_page_step = step;
    }

    /// Lines moved by the last routed viewport scroll, with its sign
    /// (test seam).
    pub fn last_scroll_step(&self) -> Option<isize> {
        self.last_scroll_step
    }

    pub fn flash_active(&self, now: Instant) -> bool {
        matches!(&self.flash, Some((_, at, duration)) if now.duration_since(*at) < *duration)
    }

    /// Upstream `setScrollbarHover` → `ScrollView.setScrollbarActive(active)`:
    /// flips the active state and marks scrollbar activity (upstream
    /// `markScrollbarActivity`, which while active installs NO hide timer — the
    /// bar stays up for as long as the pointer is on the track and gets a fresh
    /// [`SCROLLBAR_LINGER`] when it leaves). Returns whether the hover changed
    /// (the caller repaints).
    pub fn set_scrollbar_hover(&mut self, hovered: bool) -> bool {
        if hovered == self.scrollbar_hover {
            return false;
        }
        self.scrollbar_hover = hovered;
        self.scrollbar_linger = Some(Instant::now());
        true
    }

    /// `ScrollView.isScrollbarActive` (the `█` thumb).
    pub fn scrollbar_hover(&self) -> bool {
        self.scrollbar_hover
    }

    /// Whether a scrollbar drag gesture is live.
    pub fn scrollbar_dragging(&self) -> bool {
        self.scrollbar_drag.is_some()
    }

    /// Upstream `hasOverlay()`: while an overlay owns the focus the bar cannot
    /// be grabbed, the hover is cleared, and a live drag is ended (the event
    /// loop's mouse gate stops delivering the gesture's events, so the gesture
    /// must not survive the overlay).
    pub fn set_overlay_focus(&mut self, owns_focus: bool) {
        self.overlay_focus = owns_focus;
        if owns_focus {
            self.scrollbar_drag = None;
            self.scrollbar_hover = false;
            self.search.hovered_nav = None;
            self.pressed_url = None;
        }
    }

    /// The last painted jump-to-end label rect (upstream
    /// `scrollToEndIndicatorRect`); `None` when the view follows the end.
    pub fn scroll_to_end_rect(&self) -> Option<TextRect> {
        self.scroll_to_end_rect
    }

    /// Upstream `handleScrollbarMouseEvent`'s press branch: the bar consumes
    /// the press, so the selection GESTURE (anchor + dragged flag) is dropped.
    /// The painted selection itself is left alone — upstream clears only the
    /// anchor/focus there. The remembered hyperlink goes with the gesture
    /// (upstream `clearTextSelection` also drops `pressedUrl`), and so does
    /// the word-click chain (`lastClick = undefined`).
    pub fn clear_selection_gesture(&mut self) {
        self.selection_anchor = None;
        self.selection_focus = None;
        self.selection_dragged = false;
        self.selection_granularity = SelectionGranularity::Character;
        self.selection_initial_range = None;
        self.last_click = None;
        self.pressed_url = None;
    }

    /// The selection unit of the last press (upstream `selectionGranularity`);
    /// it persists after the release until the next press or scrollbar grab.
    pub fn selection_granularity(&self) -> SelectionGranularity {
        self.selection_granularity
    }

    /// The word/line range the last double/triple click selected (upstream
    /// `selectionInitialRange`), kept so a following drag extends by the same
    /// unit.
    pub fn selection_initial_range(&self) -> Option<SelectionSpan> {
        self.selection_initial_range
    }

    /// The last word click's count (1/2/3), when one is remembered
    /// (upstream `lastClick?.count`).
    pub fn last_click_count(&self) -> Option<u8> {
        self.last_click.map(|click| click.count)
    }

    /// Record one left press on `row` and return its click count (upstream
    /// `getClickCount`): a press on the SAME word within
    /// [`DOUBLE_CLICK_INTERVAL`] advances 1 → 2 → 3 → 1; any other press (or
    /// a press without a word, e.g. outside the painted line) restarts at 1
    /// and clears the chain.
    pub(crate) fn next_click_count(
        &mut self,
        row: usize,
        word: Option<(usize, usize)>,
        now: Instant,
    ) -> u8 {
        let Some((start_col, end_col)) = word else {
            self.last_click = None;
            return 1;
        };
        let count = match self.last_click {
            Some(previous)
                if now.duration_since(previous.at) <= DOUBLE_CLICK_INTERVAL
                    && previous.row == row
                    && previous.start_col == start_col
                    && previous.end_col == end_col =>
            {
                (previous.count % 3) + 1
            }
            _ => 1,
        };
        self.last_click = Some(LastClick {
            at: now,
            count,
            row,
            start_col,
            end_col,
        });
        count
    }

    /// The selection span for one point at the current granularity (upstream
    /// `getWordSelection` / `getLineSelection`), or `None` in character mode.
    fn range_at(&self, point: (usize, usize), line: &str) -> Option<SelectionSpan> {
        let (start_col, end_col) = match self.selection_granularity {
            SelectionGranularity::Character => return None,
            SelectionGranularity::Word => word_selection_columns(line, point.1)?,
            SelectionGranularity::Line => line_selection_columns(line),
        };
        Some(SelectionSpan {
            start: (point.0, start_col),
            end: (point.0, end_col),
        })
    }

    /// Move the gesture focus to `point` (upstream `updateSelectionFocus`):
    /// word/line granularity snaps to that unit and extends the INITIAL range
    /// instead of the raw point, so the selection always covers whole words /
    /// lines.
    pub(crate) fn update_selection_focus(&mut self, point: (usize, usize), line: &str) {
        let Some(initial) = self.selection_initial_range else {
            self.selection_focus = Some(point);
            return;
        };
        let Some(range) = self.range_at(point, line) else {
            self.selection_focus = Some(point);
            return;
        };
        let target_before_initial =
            (range.start.0, range.start.1) < (initial.start.0, initial.start.1);
        if target_before_initial {
            self.selection_anchor = Some(initial.end);
            self.selection_focus = Some(range.start);
        } else {
            self.selection_anchor = Some(initial.start);
            self.selection_focus = Some(range.end);
        }
    }

    /// The ordered span of the live anchor/focus gesture (`None` when they
    /// coincide or no gesture is live).
    pub(crate) fn gesture_span(&self) -> Option<SelectionSpan> {
        let (anchor, focus) = (self.selection_anchor?, self.selection_focus?);
        if anchor == focus {
            return None;
        }
        Some(super::order_span(anchor, focus))
    }

    /// The OSC 8 hyperlink remembered by the last left press, until its
    /// release decides (upstream `pressedUrl`) — diagnostics/tests.
    pub fn pressed_url(&self) -> Option<&str> {
        self.pressed_url.as_deref()
    }

    /// Expire the flash when its duration passed (upstream timer expiry). The
    /// scrollbar linger is held while the pointer is on the track (upstream
    /// `markScrollbarActivity` skips the hide timer while `scrollbarActive`).
    pub fn tick(&mut self, now: Instant) -> bool {
        let expired = self
            .flash
            .as_ref()
            .is_some_and(|(_, at, duration)| now.duration_since(*at) >= *duration);
        if expired {
            self.flash = None;
        }
        if !self.scrollbar_hover {
            if let Some(at) = self.scrollbar_linger {
                if now.duration_since(at) >= SCROLLBAR_LINGER {
                    self.scrollbar_linger = None;
                }
            }
        }
        expired
    }

    /// Whether a wall-clock transient (the copy flash, the scrollbar linger)
    /// is on screen and will expire without another event.
    pub fn transient_pending(&self) -> bool {
        self.flash.is_some() || self.scrollbar_linger.is_some()
    }

    /// [`AltScreenState::tick`] for an IDLE-aware event loop, reporting
    /// whether anything visible actually disappeared: the flash and the
    /// scrollbar linger expire on wall-clock deadlines, and nothing else
    /// repaints a quiet screen, so the caller paints one frame exactly when
    /// this returns `true` (and never spins for a transient that is gone).
    pub fn expire_transients(&mut self, now: Instant) -> bool {
        if !self.transient_pending() {
            return false;
        }
        let before = (self.flash.is_some(), self.scrollbar_linger.is_some());
        let _ = self.tick(now);
        before != (self.flash.is_some(), self.scrollbar_linger.is_some())
    }
}

// ---------------------------------------------------------------------------
// Scroll geometry (upstream ScrollView + getScrollbarGeometry)
// ---------------------------------------------------------------------------

/// Transcript/viewport geometry shared by every scroll action and by the
/// frame-level viewport update (`TuiCore::render`, upstream
/// `ScrollView.updateLayout`). The dock is clamped so at least one transcript
/// row stays visible.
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

impl ClipGeometry {
    /// Upstream `maxScrollTop = max(0, contentHeight - viewportHeight)`.
    pub fn max_scroll_top(&self) -> usize {
        self.content_height.saturating_sub(self.clip_height)
    }
}
