use super::*;

pub(crate) fn navigate_search(
    core: &mut TuiCore,
    state: &mut AltScreenState,
    dock_height: usize,
    direction: i32,
) {
    if state.search.matches.is_empty() {
        return;
    }
    let count = state.search.matches.len();
    state.search.selected = Some(match state.search.selected {
        // Nothing selected yet (or stale past the end): enter from the top
        // going forward, from the last match going backward.
        Some(selected) if selected >= count => {
            if direction < 0 {
                count - 1
            } else {
                0
            }
        }
        Some(selected) => ((selected as i64 + direction as i64).rem_euclid(count as i64)) as usize,
        None => {
            if direction < 0 {
                count - 1
            } else {
                0
            }
        }
    });
    super::scroll_to_match(core, state, dock_height);
}

/// The anchor row for a query edit (upstream `updateSearchQuery`):
/// `search.anchorRow = selected?.segments[0]?.row ?? scrollView.scrollTop`.
pub(crate) fn search_anchor(core: &TuiCore, state: &AltScreenState) -> usize {
    state
        .search
        .selected_match()
        .and_then(|matched| matched.segments.first())
        .map(|segment| segment.row)
        .unwrap_or_else(|| core.visible_top())
}

/// One typed/pasted character into the live search query (the shared
/// `updateSearchQuery` step: capture the anchor, append, re-target the
/// closest match).
pub(crate) fn insert_search_char(
    core: &mut TuiCore,
    state: &mut AltScreenState,
    dock_height: usize,
    c: char,
) {
    let anchor = super::search_anchor(core, state);
    state.search.query.push(c);
    super::retarget_search(core, state, dock_height, anchor);
}

/// Deliver a paste chunk to the OPEN search box (upstream routes a paste to
/// the focused component's `handleInput` — the re-wrapped bracketed payload
/// reaches `AltScreenSearchComponent.handleInput` and its text input inserts
/// the chunk into the query: tui.ts:1147-1153 + terminal.ts:266-272). pir's
/// Windows batch reader rewrites a fast printable run (`>=
/// CONSOLE_BURST_MIN_CHARS` keys inside one drain window) into exactly one
/// `Event::Paste`, so search text of that length arrived as a paste the
/// search family never saw: the whole run silently vanished from the box
/// (PIR-TUI-023). Expanding the chunk per character reproduces the text
/// input's insertion through the same per-character path live typing takes —
/// the per-key search work is microseconds on a materialized band.
///
/// The paste is CONSUMED here: the caller must not route it anywhere else
/// while the box owns the focus (P1-1). `true` when the box was open (the
/// chunk was consumed and the caller must repaint).
pub fn paste_into_search(
    core: &mut TuiCore,
    state: &mut AltScreenState,
    dock_height: usize,
    text: &str,
) -> bool {
    if !state.search.active {
        return false;
    }
    for c in text.chars() {
        // A single-line search box cannot represent control characters; the
        // editor's paste cleaner drops them the same way for the main input.
        if c.is_control() {
            continue;
        }
        super::insert_search_char(core, state, dock_height, c);
    }
    true
}

/// Apply a query edit: recompute the matches against the current frame,
/// select the match closest to the anchor (the first one at/after it, else
/// the last before it — upstream `refreshSearch` binary-searches for the
/// closest match), and reveal it with `scrollToMatch`
/// (upstream `tui-alt-screen.ts:616-661`). The search result text then
/// carries the current ordinal (`n/m`), not just the count.
///
/// A query edit also re-arms the backward walk ([`SearchWalk::start`]) in the
/// windowed viewport: with no match in the materialized band the loop then
/// pages older history in (`plan_search_walk`); with matches in the band the
/// walk settles on the first frame. In the regular (main-screen) viewport the
/// whole transcript is materialized, so no walk is armed — that path behaves
/// exactly as before.
pub(crate) fn retarget_search(
    core: &mut TuiCore,
    state: &mut AltScreenState,
    dock_height: usize,
    anchor: usize,
) {
    let trace = crate::search_trace::Timer::new();
    let prepare_trace = crate::search_trace::Timer::new();
    let matches = {
        let frame = core.last_frame_lines();
        let dock = dock_height.min(frame.len());
        let hint = core.last_frame_changed_rows();
        // Route the query edit through the cache: it is now keyed on the new
        // query, so the `refresh_search` after the reveal's repaint reuses
        // this parse instead of stripping the whole frame again. The renderer
        // hint keeps a stable band from re-fingerprinting (PIR-TUI-011: the
        // windowed band can shift when the reveal scrolls, and a full pass is
        // O(band) per keystroke).
        match state.search.cache.prepare_with_hint(
            &frame[..frame.len().saturating_sub(dock)],
            &state.search.query,
            hint,
        ) {
            Some(matches) => matches,
            // The normalized query did not change (e.g. a trailing space was
            // typed or deleted): the cached set is this query's set.
            None => state.search.matches.clone(),
        }
    };
    prepare_trace.log(
        "retarget_prepare",
        &[
            ("frame", core.last_frame_lines().len() as u128),
            ("matches", matches.len() as u128),
        ],
    );
    let has_matches = !matches.is_empty();
    state.search.selected = matches
        .iter()
        .position(|matched| {
            matched
                .segments
                .first()
                .is_some_and(|segment| segment.row >= anchor)
        })
        .or_else(|| has_matches.then(|| matches.len() - 1));
    state.search.matches = matches;
    // The matches here already correspond to the current rendered frame, so
    // `refresh_search` keeps them as-is on the next tick (no forced refresh)
    // and retains the selection by match key.
    state.search.frame_version = core.frame_version();
    if core.windowed_viewport() {
        state.search.walk.start(&state.search.query);
    } else {
        state.search.walk.cancel();
    }
    if has_matches {
        super::scroll_to_match(core, state, dock_height);
    } else if normalize_query(&state.search.query).is_empty() {
        // An emptied query keeps today's behavior (the view stays where the
        // last reveal left it); it also ends the search's claim on the
        // viewport, so the next query starts from the current position.
        state.search.revealed = false;
        if state.search.origin_offset.is_some() {
            state.search.origin_offset = Some(core.scroll_offset());
            state.search.origin_pinned = core.follow_suppressed();
        }
    } else {
        // A non-empty query with zero matches must not leave the viewport at
        // a position a previous prefix's reveal scrolled it to (the play
        // test's "zzz": its first `z` matched `zeta` and jumped). Return to
        // the pre-search view; a query typed without ever matching never
        // moved it, so the restore is a no-op then.
        state.search.restore_origin(core);
        state.follow_pinned_at_end = core.follow_suppressed();
    }
    trace.log(
        "retarget",
        &[
            ("query", state.search.query.len() as u128),
            ("matches", state.search.matches.len() as u128),
            (
                "selected",
                state
                    .search
                    .selected
                    .map(|s| s as u128)
                    .unwrap_or(u128::MAX),
            ),
        ],
    );
}
pub fn refresh_search(
    state: &mut AltScreenState,
    frame: &[String],
    dock_height: usize,
    frame_version: u64,
) -> bool {
    refresh_search_impl(state, frame, dock_height, frame_version, None, false)
}

/// [`refresh_search`] with the renderer's changed-row hint: `None` means no
/// raw frame row changed since the previous render, `Some((first, last))`
/// means only that inclusive range may have. The hint skips the whole-band
/// fingerprint pass on an unchanged frame and narrows it to the changed rows
/// otherwise; row-count changes and query edits still force the full pass.
pub fn refresh_search_with_hint(
    state: &mut AltScreenState,
    frame: &[String],
    dock_height: usize,
    frame_version: u64,
    changed_rows: Option<(usize, usize)>,
) -> bool {
    refresh_search_impl(state, frame, dock_height, frame_version, changed_rows, true)
}

fn refresh_search_impl(
    state: &mut AltScreenState,
    frame: &[String],
    dock_height: usize,
    frame_version: u64,
    changed_rows: Option<(usize, usize)>,
    trust_hint: bool,
) -> bool {
    if !state.search.active {
        return false;
    }
    let trace = crate::search_trace::Timer::new();
    // `u64::MAX` is the tests' "force a refresh" sentinel.
    let forced = state.search.frame_version == u64::MAX;
    if !forced && state.search.frame_version == frame_version {
        return false;
    }
    let transcript = &frame[..frame.len().saturating_sub(dock_height.min(frame.len()))];
    // The hint indexes the FULL frame; clip it to the transcript (the dock
    // changes cannot move a match) and keep `None` = no transcript row changed.
    let hint = if trust_hint {
        changed_rows.and_then(|(first, last)| {
            if transcript.is_empty() || first >= transcript.len() {
                None
            } else {
                Some((first, last.min(transcript.len() - 1)))
            }
        })
    } else {
        None
    };
    if trust_hint
        && hint.is_none()
        && state.search.cache.is_current(&state.search.query)
        && state.search.cache.cached_rows() == transcript.len()
    {
        // Nothing under the search changed: keep the match set and selection
        // without hashing a single row.
        state.search.frame_version = frame_version;
        trace.log(
            "refresh",
            &[("mode", 1), ("rows", transcript.len() as u128), ("hint", 0)],
        );
        return true;
    }
    let previous_key = state
        .search
        .selected_match()
        .map(match_key)
        .unwrap_or_default();
    // Content-keyed: a rendered frame whose text matches the cached one does
    // no corpus work even though its version advanced (`TuiCore` bumps the
    // version on every render, unchanged or not).
    let recomputed = if trust_hint {
        state
            .search
            .cache
            .prepare_with_hint(transcript, &state.search.query, hint)
    } else {
        state.search.cache.prepare(transcript, &state.search.query)
    };
    state.search.frame_version = frame_version;
    let Some(matches) = recomputed else {
        // Same query + same rendered text: the cached match set — and with
        // it the selection — is already current. The version still moved, so
        // report the accepted refresh.
        trace.log(
            "refresh",
            &[
                ("mode", 2),
                ("rows", transcript.len() as u128),
                ("hint", hint.is_some() as u128),
            ],
        );
        return true;
    };
    state.search.matches = matches;
    if previous_key.is_empty() {
        // First search on this query: keep nothing selected so the box shows
        // `n/m` without a current match until the user navigates (upstream
        // `selectedIndex = -1` on a fresh query).
        state.search.selected = None;
        trace.log(
            "refresh",
            &[
                ("mode", 3),
                ("rows", transcript.len() as u128),
                ("matches", state.search.matches.len() as u128),
                ("hint", hint.is_some() as u128),
            ],
        );
        return true;
    }
    state.search.selected = state
        .search
        .matches
        .iter()
        .position(|matched| match_key(matched) == previous_key);
    trace.log(
        "refresh",
        &[
            ("mode", 4),
            ("rows", transcript.len() as u128),
            ("matches", state.search.matches.len() as u128),
            ("hint", hint.is_some() as u128),
        ],
    );
    true
}

// ---------------------------------------------------------------------------
// OSC 8 hyperlinks (upstream `utils.ts::getOsc8LinkAtColumn` + `openUrl`)
// ---------------------------------------------------------------------------
