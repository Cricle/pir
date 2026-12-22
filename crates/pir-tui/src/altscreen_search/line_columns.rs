use super::*;

/// The ANSI-stripped frame line for an absolute buffer row (the same source
/// `selection_text` slices).
pub(crate) fn plain_frame_line(core: &TuiCore, row: usize) -> String {
    core.last_frame_lines()
        .get(row)
        .map(|line| ansi::strip_ansi(line))
        .unwrap_or_default()
}

// ---------------------------------------------------------------------------
// Input routing
// ---------------------------------------------------------------------------

fn is_plain_char(key: &KeyEvent) -> Option<char> {
    if key
        .modifiers
        .intersects(KeyModifiers::CONTROL | KeyModifiers::ALT)
    {
        return None;
    }
    match key.code {
        KeyCode::Char(c) => Some(c),
        _ => None,
    }
}

/// Route one key press through the alt-screen family (upstream
/// `handleViewportInput` + the interactive-mode `app.*` editor actions).
/// The caller must already have established that no dialog/selector overlay
/// owns the focus — this router never sees those.
pub fn route_alt_screen_key(
    key: &KeyEvent,
    core: &mut TuiCore,
    state: &mut AltScreenState,
    dock_height: usize,
) -> AltKeyRoute {
    // Re-sync the follow-pin mirror (see [`AltScreenState::follow_pinned_at_end`])
    // with the core before the key's action runs, and keep the screen-height
    // hint fresh (the follow decorator needs it after an `invalidate_frame`).
    state.follow_pinned_at_end = core.follow_suppressed();
    state.screen_rows = core.rows().max(1);
    // `tui.altScreen.search`: resolved through the live map (settings
    // override first) and the platform defaults (`ctrl+f` where
    // `useWindowsKeybindings()` holds — native Windows and WSL — `ctrl+shift+f`
    // elsewhere). In fullscreen mode this intentionally shadows the editor's
    // `ctrl+f` (cursorRight) on the Windows branch.
    if state.matches_alt_key("tui.altScreen.search", key) {
        state.search.active = !state.search.active;
        if state.search.active {
            state
                .search
                .begin(core.scroll_offset(), core.follow_suppressed());
        } else {
            state.search.close();
        }
        return AltKeyRoute::Consumed;
    }

    // `app.suspend` (ctrl+z) and `app.thinking.toggle` (ctrl+t) are NOT routed
    // here: they are editor actions upstream (`defaultEditor.onAction`,
    // interactive-mode.ts:3101/3110), so the caller dispatches them through
    // the keybinding table BEFORE this router — which keeps the native-win32
    // EMPTY `app.suspend` default (ctrl+z must not respond) and settings
    // overrides authoritative.

    // While the search box is open it owns the keyboard (upstream: the search
    // overlay holds the focus). The three binding-backed ids resolve through
    // the live map first (W11-C), with the upstream default shapes as the
    // fallback for a host without a keybinding map.
    //
    // Two passes, because `searchNext` (`ctrl+g`) and `searchPrevious`
    // (`ctrl+shift+g`) differ only in SHIFT and [`KeyCombo::matches`] ignores
    // SHIFT on letters for legacy terminals. Upstream `matchesKey` requires
    // the full modifier set, so a terminal that DOES report SHIFT (kitty /
    // modifyOtherKeys) must resolve `ctrl+shift+g` to `previous`; the lenient
    // pass then covers the legacy report where the two chords are one event.
    if state.search.active {
        let direction = SEARCH_NAV_IDS
            .iter()
            .find(|(id, _)| state.matches_alt_key_exact(id, key))
            .or_else(|| {
                SEARCH_NAV_IDS
                    .iter()
                    .find(|(id, _)| state.matches_alt_key(id, key))
            })
            .map(|(_, direction)| *direction);
        if let Some(direction) = direction {
            super::navigate_search(core, state, dock_height, direction);
            return AltKeyRoute::Consumed;
        }
        if state.matches_alt_key("tui.altScreen.searchClose", key) {
            state.search.close();
            return AltKeyRoute::Consumed;
        }
        if let KeyCode::Backspace = key.code {
            // Upstream `updateSearchQuery`: capture the anchor (the
            // current match's first row, else the viewport top) BEFORE
            // the edit, then re-target the closest match at/after it.
            let anchor = super::search_anchor(core, state);
            state.search.query.pop();
            super::retarget_search(core, state, dock_height, anchor);
            return AltKeyRoute::Consumed;
        }
        if let Some(c) = is_plain_char(key) {
            super::insert_search_char(core, state, dock_height, c);
            return AltKeyRoute::Consumed;
        }
        // Swallow everything else while the search box is focused.
        return AltKeyRoute::Consumed;
    }

    // Viewport scroll keys (upstream `tui.altScreen.*`, which intentionally
    // shadow the unmodified editor bindings in fullscreen mode). The key
    // ORDER is upstream's (`tui-alt-screen.ts:746-789`): page → half page →
    // line → prompt jumps → top/bottom. Every id resolves through
    // [`AltScreenState::matches_alt_key`], so a settings override (including an
    // empty list that unbinds a default) replaces the default and the
    // platform-variant prompt/search chords come from
    // `config/keybindings.rs`.
    let rows = core.rows().max(1);
    // The primary scroll view is the transcript above the dock (upstream
    // `getPrimaryScrollView().viewportHeight`).
    let viewport_height = rows.saturating_sub(dock_height.min(rows)).max(1);
    let viewport_step = viewport_height.saturating_sub(PAGE_SCROLL_OVERLAP).max(1);
    // Upstream `tui.altScreen.halfPageUp/Down`:
    // `max(1, floor(viewportHeight / 2))` — the raw viewport height, NOT the
    // page step (no overlap subtraction, `tui-alt-screen.ts:762-770`).
    let half_step = state.half_page_step.unwrap_or(viewport_height / 2).max(1);
    // Scroll deltas are top-anchored upstream and end-anchored here, hence
    // the sign flip: `scroll_offset` counts lines back from the transcript
    // end (0 = live follow), so showing earlier content *increases* it — an
    // upstream `scrollBy(-n)` maps to `+n`.
    let mut step = |state: &mut AltScreenState, delta: isize| {
        state.last_scroll_step = Some(delta);
        super::scroll_by(core, state, dock_height, delta);
    };
    if state.matches_alt_key("tui.altScreen.pageUp", key) {
        step(state, viewport_step as isize);
        return AltKeyRoute::Consumed;
    }
    if state.matches_alt_key("tui.altScreen.pageDown", key) {
        step(state, -(viewport_step as isize));
        return AltKeyRoute::Consumed;
    }
    if state.matches_alt_key("tui.altScreen.halfPageUp", key) {
        step(state, half_step as isize);
        return AltKeyRoute::Consumed;
    }
    if state.matches_alt_key("tui.altScreen.halfPageDown", key) {
        step(state, -(half_step as isize));
        return AltKeyRoute::Consumed;
    }
    if state.matches_alt_key("tui.altScreen.lineUp", key) {
        step(state, 1);
        return AltKeyRoute::Consumed;
    }
    if state.matches_alt_key("tui.altScreen.lineDown", key) {
        step(state, -1);
        return AltKeyRoute::Consumed;
    }
    // Semantic prompt jumps (`tui.altScreen.previousPrompt` / `nextPrompt`).
    if state.matches_alt_key("tui.altScreen.previousPrompt", key) {
        super::scroll_to_prompt(core, state, dock_height, -1);
        return AltKeyRoute::Consumed;
    }
    if state.matches_alt_key("tui.altScreen.nextPrompt", key) {
        super::scroll_to_prompt(core, state, dock_height, 1);
        return AltKeyRoute::Consumed;
    }
    if state.matches_alt_key("tui.altScreen.top", key) {
        // Upstream `tui.altScreen.top` (ctrl+home): earliest content.
        super::scroll_by(core, state, dock_height, isize::MAX / 4);
        // PIR-TUI-027: the materialized band extends one chunk per frame, so
        // reaching the true session start needs a persistent target the loop
        // keeps re-anchoring to (see `TuiCore::set_band_top_target`). Any
        // other scroll clears it inside `TuiCore::scroll_to`.
        core.set_band_top_target(true);
        return AltKeyRoute::Consumed;
    }
    if state.matches_alt_key("tui.altScreen.bottom", key) {
        // Upstream `tui.altScreen.bottom` (ctrl+end): back to live follow.
        super::scroll_by(core, state, dock_height, isize::MIN / 4);
        return AltKeyRoute::Consumed;
    }
    AltKeyRoute::Passthrough
}
