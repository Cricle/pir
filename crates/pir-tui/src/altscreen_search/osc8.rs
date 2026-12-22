use super::*;

/// The OSC 8 hyperlink covering a visible terminal column of one frame line —
/// the pure port of upstream `getOsc8LinkAtColumn` (`utils.ts:358-382`), the
/// function `TuiAltScreen.handleSelectionMouseEvent` calls on a left press to
/// remember the link under the pointer (`pressedUrl`).
///
/// The walk is upstream's: escape sequences are consumed without advancing a
/// column (upstream `extractAnsiCode` / `ansiCodeLength`), an OSC 8 sequence
/// (`ESC ] 8 ; <params> ; <url> <BEL | ESC \>`) makes its URL the active one,
/// a sequence with an empty URL closes the link (upstream's
/// `hyperlink[1] || undefined`), and every visible grapheme cluster covers
/// `column .. column + width` — a tab counts three cells. The FIRST cluster
/// whose span contains `column` answers with the URL active at that cell;
/// columns past the line's last cell answer `None` (upstream's loop simply
/// runs out).
///
/// Anything else in the line is not a link: an OSC sequence that is not OSC 8,
/// or an `8;` code with no second `;` (`ESC ] 8 ; x BEL`), leaves the active
/// URL untouched, and an escape sequence that never terminates is ordinary
/// text (upstream `extractAnsiCode` answers `null` for it).
pub fn osc8_link_at_column(line: &str, column: usize) -> Option<String> {
    let chars: Vec<char> = line.chars().collect();
    let mut active: Option<String> = None;
    let mut current_column = 0usize;
    let mut position = 0usize;
    while position < chars.len() {
        if chars[position] == '\x1b' {
            let Some(length) = ansi_code_length_at(&chars, position) else {
                // An unterminated escape is text, not a sequence (upstream
                // `extractAnsiCode` returns null): it advances by one char and
                // measures as a zero-width cluster like any other control.
                position += 1;
                continue;
            };
            let code: String = chars[position..position + length].iter().collect();
            if let Some(url) = osc8_url_in_code(&code) {
                active = (!url.is_empty()).then_some(url);
            }
            position += length;
            continue;
        }
        // The text run up to the next POSITION where a valid escape sequence
        // starts (upstream's `textEnd` scan); clusters inside it advance the
        // column counter and the covering one answers.
        let run_start = position;
        while position < chars.len()
            && (chars[position] != '\x1b' || ansi_code_length_at(&chars, position).is_none())
        {
            position += 1;
        }
        let run: String = chars[run_start..position].iter().collect();
        for cluster in UnicodeSegmentation::graphemes(run.as_str(), true) {
            let width = if cluster == "\t" {
                3
            } else {
                ansi::grapheme_width(cluster)
            };
            if column >= current_column && column < current_column + width {
                return active;
            }
            current_column += width;
        }
    }
    None
}

/// Length in chars of the ANSI/OSC/APC escape sequence starting at `position`,
/// `None` when no sequence starts there (upstream `ansiCodeLength`,
/// `utils.ts:452-482`). Upstream counts a CSI sequence only when it ends in one
/// of the finals it recognizes (`m`/`G`/`K`/`H`/`J`), and an OSC/APC string
/// only when it is terminated (`BEL` or `ESC \`); anything else is text.
fn ansi_code_length_at(chars: &[char], position: usize) -> Option<usize> {
    if chars.get(position) != Some(&'\x1b') {
        return None;
    }
    match chars.get(position + 1) {
        Some('[') => {
            for (offset, c) in chars[position + 2..].iter().enumerate() {
                if matches!(c, 'm' | 'G' | 'K' | 'H' | 'J') {
                    return Some(offset + 3);
                }
            }
            None
        }
        Some(']') | Some('_') => {
            let mut index = position + 2;
            while index < chars.len() {
                if chars[index] == '\x07' {
                    return Some(index + 1 - position);
                }
                if chars[index] == '\x1b' && chars.get(index + 1) == Some(&'\\') {
                    return Some(index + 2 - position);
                }
                index += 1;
            }
            None
        }
        _ => None,
    }
}

/// The URL an extracted OSC 8 code activates — `Some(String::new())` when the
/// code CLOSES the link — or `None` when the code is not an OSC 8 hyperlink.
///
/// Upstream tests the extracted code against
/// `/^\x1b\]8;[^;]*;([^\x07\x1b]*)(?:\x07|\x1b\\)$/` (`utils.ts:365-367`),
/// which fixes the split exactly: the params group is `[^;]*`, so the FIRST
/// `;` after `8;` ends it, and the URL is everything after that `;` up to the
/// terminator — semicolons INCLUDED, since its group is `[^\x07\x1b]*` (only
/// the terminator bytes are excluded). Probed against the regex:
/// `ESC]8;a=b;c;real BEL` activates `c;real` and `ESC]8;a;b;c BEL` activates
/// `b;c`. An `8;` code with no second `;` at all matches nothing, so the
/// caller leaves the active URL untouched.
fn osc8_url_in_code(code: &str) -> Option<String> {
    let rest = code.strip_prefix("\x1b]8;")?;
    let body = rest
        .strip_suffix('\x07')
        .or_else(|| rest.strip_suffix("\x1b\\"))?;
    // Everything after the first `;` is the URL (upstream's `[^;]*;` prefix);
    // with no second `;` there is no URL at all.
    let url = body.split_once(';')?.1;
    if url.contains('\x07') || url.contains('\x1b') {
        return None;
    }
    Some(url.to_string())
}

// ---------------------------------------------------------------------------
// Mouse routing (upstream parseWheelEvent/routeWheel + selection handlers)
// ---------------------------------------------------------------------------

/// Route one crossterm mouse event through the alt-screen family (upstream
/// `TuiAltScreen.handleMouseEvent`'s pipeline) and report the side effect the
/// caller owns.
///
/// Pipeline order (upstream `tui-alt-screen.ts:906-961`): wheel → scrollbar
/// drag continuation → search navigation buttons → jump-to-end indicator →
/// scrollbar press → scrollbar hover → right-click paste → text selection.
/// The event loop must already have established that no dialog/selector owns
/// the focus — except for the wheel, whose primary fallback deliberately
/// reaches the transcript under an overlay (D18). Callers that keep the
/// overlay state in [`AltScreenState::set_overlay_focus`] get the scrollbar
/// and the buttons to refuse gestures too.
pub fn handle_mouse_event_route(
    event: MouseEvent,
    core: &mut TuiCore,
    state: &mut AltScreenState,
    config: &AltScreenConfig,
    wheel: &mut WheelScrollAccelerator,
    dock_height: usize,
    copy_text: &dyn Fn(&str) -> bool,
) -> AltMouseRoute {
    let rows = core.rows().max(1);
    let width = core.columns().max(1);
    // The clip the last frame painted (see [`clip_geometry`]): the scrollbar
    // and indicator hit-tests resolve through it exactly like their paint.
    let clip = clip_geometry(&core.painted_layout());
    let transient = state.scrollbar_linger.is_some();
    // Keep the decorator's follow-pin mirror and screen-height hint in sync
    // with the core.
    state.follow_pinned_at_end = core.follow_suppressed();
    state.screen_rows = core.rows().max(1);

    // Wheel (upstream `handleViewportInput`'s wheel branch → `routeWheel`),
    // which also refreshes the scrollbar hover (`routeWheel`'s
    // `updateScrollbarHover`).
    if matches!(
        event.kind,
        MouseEventKind::ScrollUp | MouseEventKind::ScrollDown
    ) {
        let direction: i32 = if event.kind == MouseEventKind::ScrollUp {
            -1
        } else {
            1
        };
        // Alt+wheel moves five times as far (upstream
        // `ALT_WHEEL_SCROLL_MULTIPLIER`, applied when the SGR button code
        // carries the Alt bit — crossterm reports it as a modifier).
        let multiplier = if event.modifiers.contains(KeyModifiers::ALT) {
            ALT_WHEEL_SCROLL_MULTIPLIER
        } else {
            1
        };
        let lines = wheel.next(direction, super::now_millis()) * multiplier;
        // Upstream `routeWheel`'s delta sign: a wheel notch moves
        // `lines` rows toward the end (positive = down). pir's
        // offset-from-end negates it (wheel-up → earlier content), so the
        // chain runs in upstream's top-anchored `scrollTop` units and the
        // transcript converts at the boundary.
        super::route_wheel_event(
            core,
            state,
            dock_height,
            rows,
            event.row as usize,
            direction as i64 * lines as i64,
        );
        super::update_scrollbar_hover(state, config, &clip, width, &event, transient);
        return AltMouseRoute::Repaint;
    }

    // A live scrollbar drag owns every pointer event (upstream
    // `handleScrollbarMouseEvent`'s drag branch): the release ends it, any
    // other pointer event keeps scrubbing — and no text selection can start
    // while the bar is held.
    if let Some(grab_offset) = state.scrollbar_drag {
        if matches!(event.kind, MouseEventKind::Up(_)) {
            state.scrollbar_drag = None;
            return AltMouseRoute::Repaint;
        }
        if let Some(geometry) = scrollbar_geometry(clip, width, config.scrollbar, true, transient) {
            super::scroll_scrollbar_to_pointer(
                core,
                state,
                &geometry,
                event.row as usize,
                grab_offset,
            );
        }
        return AltMouseRoute::Repaint;
    }

    let mut repaint = false;

    // Search navigation buttons (upstream `handleSearchMouseEvent`): the
    // hover follows the pointer on every event, a left press navigates. The
    // control is checked BEFORE the indicator and the scrollbar, and a press
    // inside the search overlay never reaches the selection gesture.
    let nav_direction = if state.search.active && !state.overlay_focus {
        search_box_layout(width).and_then(|layout| {
            search_navigation_direction_at(&layout, event.row as usize, event.column as usize)
        })
    } else {
        None
    };
    if state.search.set_hovered_navigation(nav_direction) {
        repaint = true;
    }
    if let Some(direction) = nav_direction {
        if is_left_press(&event) {
            super::navigate_search(core, state, dock_height, direction.delta());
            return AltMouseRoute::Repaint;
        }
    }

    // Jump-to-end indicator (upstream `handleScrollToEndIndicatorMouseEvent`):
    // a left press anywhere inside the painted label scrolls to the bottom
    // (`scrollToBottom` → `ScrollView.scrollToEnd`, which resumes follow); a
    // press next to it falls through to the selection.
    if !state.overlay_focus && !core.is_following() {
        let label = scroll_to_end_indicator_text();
        let bar_column = scrollbar_geometry(clip, width, config.scrollbar, false, transient)
            .map(|geometry| geometry.column);
        if let Some(rect) =
            scroll_to_end_indicator_rect(clip, width, bar_column, ansi::visible_width(&label))
        {
            if is_left_press(&event)
                && event.row as usize == rect.row
                && event.column as usize >= rect.column
                && (event.column as usize) < rect.column + rect.width
            {
                // Upstream `scrollToEnd()` marks scrollbar activity when the
                // view actually changed (scrollTop or follow state).
                let changed = core.scroll_offset() != 0 || core.follow_suppressed();
                core.set_scroll_offset(0);
                state.follow_pinned_at_end = false;
                if changed {
                    state.scrollbar_linger = Some(Instant::now());
                }
                return AltMouseRoute::Repaint;
            }
        }
    }

    // Scrollbar press (upstream `handleScrollbarMouseEvent`'s press branch):
    // a left press on the bar's column over the track grabs it — on the thumb
    // with a relative grab, on the track with a center grab plus an immediate
    // jump to the pointer. The press clears the selection gesture (the bar
    // consumes it).
    //
    // The hit-test passes `include_hidden_auto = true`, a deliberate
    // deviation from upstream's visible-bar-only press: a hidden `"auto"`
    // bar has already faded by the time the user presses it again (e.g.
    // after dragging to the top, waiting out `SCROLLBAR_LINGER` and pressing
    // the same column), and the press itself proves the pointer is on the
    // track. Without this the press fell through to text selection, so the
    // second drag never moved the view. `scrollbar_geometry` still returns
    // `None` for `"hidden"` and for a transcript without overflow, so a
    // press on empty space stays a selection.
    if !state.overlay_focus && is_left_press(&event) {
        if let Some(geometry) = scrollbar_geometry(clip, width, config.scrollbar, true, transient) {
            let pointer_column = event.column as usize;
            let pointer_row = event.row as usize;
            let track_row = pointer_row.saturating_sub(geometry.track_top);
            let on_track = pointer_row >= geometry.track_top && track_row < geometry.track_height;
            if pointer_column == geometry.column && on_track {
                let on_thumb = track_row >= geometry.thumb_top
                    && track_row < geometry.thumb_top + geometry.thumb_height;
                let grab_offset = if on_thumb {
                    track_row - geometry.thumb_top
                } else {
                    geometry.thumb_height / 2
                };
                state.set_scrollbar_hover(true);
                state.clear_selection_gesture();
                if !on_thumb {
                    super::scroll_scrollbar_to_pointer(
                        core,
                        state,
                        &geometry,
                        pointer_row,
                        grab_offset,
                    );
                }
                state.scrollbar_drag = Some(grab_offset);
                return AltMouseRoute::Repaint;
            }
        }
    }

    // Scrollbar hover (upstream `if (!this.scrollbarDrag)
    // this.updateScrollbarHover(...)`): with `includeHiddenAuto = true`, so
    // merely entering a hidden `"auto"` bar's track reveals it in the active
    // glyph and keeps it up while the pointer stays.
    if super::update_scrollbar_hover(state, config, &clip, width, &event, transient) {
        repaint = true;
    }

    // Windows right-click paste (upstream `handleRightClickPaste`): the caller
    // reads the clipboard and injects it as a bracketed paste into the focused
    // component — see [`AltMouseRoute::PasteClipboard`].
    if matches!(event.kind, MouseEventKind::Down(MouseButton::Right))
        && is_right_click_paste(
            &event,
            cfg!(windows),
            std::env::var("TERM_PROGRAM").ok().as_deref(),
        )
    {
        return AltMouseRoute::PasteClipboard;
    }

    // The caller's gate (`transcript_mouse_route`) already stops every
    // non-wheel event while a dialog/selector owns the focus; when the state
    // has been told about the overlay anyway, no gesture may start here.
    if state.overlay_focus {
        return repaint_route(repaint);
    }

    match event.kind {
        MouseEventKind::Down(MouseButton::Left) => {
            // A press clears any previous selection and starts a new gesture
            // (upstream `handleSelectionMouseEvent` press branch). A second
            // press on the same word within [`DOUBLE_CLICK_INTERVAL`] selects
            // that word; a third selects the whole line. The OSC 8 hyperlink
            // under the press point is only captured for a character-granularity
            // press (upstream `pressedUrl = range ? undefined : …`) — a
            // word/line click never opens a link.
            let point = super::mouse_point(&event, core);
            let line = super::plain_frame_line(core, point.0);
            let word = word_selection_columns(&line, point.1);
            let click_count = state.next_click_count(point.0, word, Instant::now());
            let range = match click_count {
                2 => word.map(|(start_col, end_col)| SelectionSpan {
                    start: (point.0, start_col),
                    end: (point.0, end_col),
                }),
                3 => {
                    let (start_col, end_col) = line_selection_columns(&line);
                    Some(SelectionSpan {
                        start: (point.0, start_col),
                        end: (point.0, end_col),
                    })
                }
                _ => None,
            };
            state.selection_granularity = match click_count {
                2 => SelectionGranularity::Word,
                3 => SelectionGranularity::Line,
                _ => SelectionGranularity::Character,
            };
            state.selection_initial_range = range;
            state.selection_anchor = Some(range.map_or(point, |span| span.start));
            state.selection_focus = Some(range.map_or(point, |span| span.end));
            state.selection_dragged = false;
            state.selection = range;
            state.pressed_url = if range.is_some() {
                None
            } else {
                super::osc8_link_at_point(core, &event)
            };
            AltMouseRoute::Repaint
        }
        MouseEventKind::Drag(MouseButton::Left) => {
            let Some(anchor) = state.selection_anchor else {
                return repaint_route(repaint);
            };
            let focus = super::mouse_point(&event, core);
            state.selection_dragged = anchor != focus;
            // Upstream's motion branch drops the remembered link and the
            // click chain unconditionally: a drag that wanders back onto the
            // press cell is still not a click (`selectionDragged` is set
            // there), and the next press starts a fresh click count.
            state.pressed_url = None;
            state.last_click = None;
            let line = super::plain_frame_line(core, focus.0);
            state.update_selection_focus(focus, &line);
            state.selection = state.gesture_span();
            AltMouseRoute::Repaint
        }
        MouseEventKind::Up(MouseButton::Left) => {
            let Some(anchor) = state.selection_anchor else {
                return repaint_route(repaint);
            };
            let point = super::mouse_point(&event, core);
            let line = super::plain_frame_line(core, point.0);
            // Upstream `updateSelectionFocus` runs on release too, so a drag
            // ending inside a word snaps the range to that word.
            state.update_selection_focus(point, &line);
            // Upstream's `isClick`: nothing dragged and the release landed
            // back on the press point (the scroll-view identity is trivially
            // satisfied — pir paints one scrollable, and the pin/mirror stays
            // consistent). It decides whether the remembered link counts; the
            // release always drops it (`clickedUrl = isClick ? pressedUrl :
            // undefined`, then `pressedUrl = undefined`).
            let is_click = !state.selection_dragged && anchor == point;
            let clicked_url = if is_click {
                state.pressed_url.take()
            } else {
                state.pressed_url = None;
                None
            };
            if let Some(url) = clicked_url {
                // Upstream clears the selection it was about to make
                // (`selectionAnchor`/`selectionFocus = undefined`) and consumes
                // the click: no component dispatch, no copy-on-select, no
                // flash — `openUrl` is invoked instead (best-effort there; the
                // caller launches the browser here).
                state.selection = None;
                state.selection_dragged = false;
                state.selection_anchor = None;
                state.selection_focus = None;
                state.selection_granularity = SelectionGranularity::Character;
                state.selection_initial_range = None;
                return AltMouseRoute::OpenUrl(url);
            }
            let span = state.gesture_span();
            // The gesture is over: drop the anchor/focus (the painted
            // `selection` is kept). The granularity and initial range stay
            // until the next press/scrollbar grab, exactly like upstream's
            // `selectionGranularity` / `selectionInitialRange`.
            state.selection_anchor = None;
            state.selection_focus = None;
            let Some(span) = span else {
                // Plain click (or a release that came back to the press
                // point): no selection, no copy (upstream clears on click
                // without drag and does not copy).
                state.selection = None;
                return repaint_route(repaint);
            };
            state.selection = Some(span);
            if config.copy_on_select {
                let frame = core.last_frame_lines();
                let copied = selection_text(frame, &span)
                    .map(|text| copy_text(&text))
                    .unwrap_or(false);
                if copied {
                    state.flash("Copied!", DEFAULT_FLASH_DURATION);
                } else {
                    state.flash("Copy failed", COPY_ERROR_FLASH_DURATION);
                }
            }
            AltMouseRoute::Repaint
        }
        // Non-left presses and horizontal wheel events have no alt-screen
        // behavior (upstream `routeWheel` only handles the vertical wheel and
        // the left-button selection gesture); the hover above may still have
        // changed.
        MouseEventKind::Up(_)
        | MouseEventKind::Drag(_)
        | MouseEventKind::Moved
        | MouseEventKind::Down(_)
        | MouseEventKind::ScrollLeft
        | MouseEventKind::ScrollRight => repaint_route(repaint),
        MouseEventKind::ScrollUp | MouseEventKind::ScrollDown => AltMouseRoute::Ignore,
    }
}

/// "Repaint when the interaction layer changed" as a route.
fn repaint_route(repaint: bool) -> AltMouseRoute {
    if repaint {
        AltMouseRoute::Repaint
    } else {
        AltMouseRoute::Ignore
    }
}

/// [`handle_mouse_event_route`] reduced to "repaint?" for callers that do not
/// own the Windows right-click paste (upstream returns nothing to render for
/// it: the paste handler requests its own render after injecting the text).
pub fn handle_mouse_event(
    event: MouseEvent,
    core: &mut TuiCore,
    state: &mut AltScreenState,
    config: &AltScreenConfig,
    wheel: &mut WheelScrollAccelerator,
    dock_height: usize,
    copy_text: &dyn Fn(&str) -> bool,
) -> bool {
    matches!(
        handle_mouse_event_route(event, core, state, config, wheel, dock_height, copy_text),
        AltMouseRoute::Repaint
    )
}

/// Whether the event is a bare left-button press (upstream's
/// `!event.release && (button & 32) === 0 && (button & 3) === 0`).
fn is_left_press(event: &MouseEvent) -> bool {
    matches!(event.kind, MouseEventKind::Down(MouseButton::Left))
}

/// The Windows right-click paste gate (upstream `handleRightClickPaste`):
/// `process.platform === "win32"`, `TERM_PROGRAM` is not VS Code, the event is
/// a PRESS of the bare secondary button (modifiers make it a different SGR
/// button code upstream, which fails the `button !== 2` test).
pub fn is_right_click_paste(event: &MouseEvent, windows: bool, term_program: Option<&str>) -> bool {
    if !right_click_paste_enabled(windows, term_program) {
        return false;
    }
    if event
        .modifiers
        .intersects(KeyModifiers::CONTROL | KeyModifiers::ALT | KeyModifiers::SHIFT)
    {
        return false;
    }
    matches!(event.kind, MouseEventKind::Down(MouseButton::Right))
}
