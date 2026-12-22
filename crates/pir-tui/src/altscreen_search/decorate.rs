use super::*;

/// Paint the alt-screen interaction layer onto the painted frame lines.
/// Called by [`TuiCore::render`] through the decorator hook.
pub fn decorate_frame(
    lines: &mut [String],
    ctx: FrameDecorateContext,
    state: &mut AltScreenState,
    config: &AltScreenConfig,
) {
    if lines.is_empty() || ctx.width == 0 {
        return;
    }
    let now = Instant::now();
    state.tick(now);
    let search_visible = state.search.active && !state.search.matches.is_empty();
    let search_ranges = if search_visible {
        search_ranges_by_row(&state.search.matches, state.search.selected)
    } else {
        std::collections::BTreeMap::new()
    };
    let selection = state.selection.filter(|selection| !selection.is_empty());

    // Transcript rows and the dock under them, and only rows that are
    // actually on screen: the diff renderer would treat changes above the
    // viewport as a full repaint. The dock rows are always painted (the dock
    // bottoms the frame), so the selection highlight reaches the
    // editor/footer/dialog rows exactly like the transcript's.
    let dock_start = ctx.dock_start.min(lines.len());
    let first = if ctx.windowed {
        0
    } else {
        ctx.visible_top.min(dock_start)
    };
    for index in first..lines.len() {
        // Windowed frames paint a transcript window with the dock directly
        // under it (a gap in buffer coordinates); the follow frame paints the
        // whole buffer verbatim. Both map a dock row to
        // `transcript_end + (index - dock_start)` (in the follow path
        // `dock_start == ctx.transcript_end`, so the formula keeps
        // `index == absolute_row`).
        let absolute_row = if index < dock_start {
            if ctx.windowed {
                ctx.window_start + index
            } else {
                index
            }
        } else {
            ctx.transcript_end + (index - dock_start)
        };
        let Some(line) = lines.get_mut(index) else {
            continue;
        };
        // Selection paint first (upstream paints the selection under the
        // search highlight).
        if let Some(selection) = selection {
            if absolute_row >= selection.start.0 && absolute_row <= selection.end.0 {
                let start_col = if absolute_row == selection.start.0 {
                    selection.start.1
                } else {
                    0
                };
                let end_col = if absolute_row == selection.end.0 {
                    selection.end.1
                } else {
                    usize::MAX
                };
                if start_col < end_col {
                    *line = splice_columns(
                        line,
                        &[(start_col, end_col, SELECTION_OPEN, SELECTION_CLOSE)],
                    );
                }
            }
        }
        // Search match paint.
        if search_visible {
            let mut ranges: Vec<(usize, usize, &'static str, &'static str)> = Vec::new();
            if let Some(segments) = search_ranges.get(&absolute_row) {
                ranges.reserve(segments.len());
                for &(start_col, end_col, current) in segments {
                    if start_col < end_col {
                        ranges.push((
                            start_col,
                            end_col,
                            if current {
                                CURRENT_MATCH_OPEN
                            } else {
                                MATCH_OPEN
                            },
                            if current {
                                CURRENT_MATCH_CLOSE
                            } else {
                                MATCH_CLOSE
                            },
                        ));
                    }
                }
            }
            if !ranges.is_empty() {
                ranges.sort_by_key(|(start, _, _, _)| *start);
                *line = splice_columns(line, &ranges);
            }
        }
    }

    // The transcript clip the scrollbar math, the indicator and the mouse
    // router share (upstream `getScrollViewBox`): `screen_base` is the line
    // index of screen row 0, the track covers the clip's rows, and `scroll_top`
    // is the absolute buffer row painted at its top. The windowed frame IS the
    // screen; the follow frame is bottom-anchored, so its screen top is
    // resolved through [`follow_screen_top`] and remembered for the frames
    // whose ctx value core had to reset.
    let dock = ctx.dock_start.min(lines.len());
    let (screen_base, clip) = if ctx.windowed {
        state.screen_rows = lines.len();
        (
            0,
            ClipGeometry {
                clip_height: dock,
                content_height: ctx.transcript_end,
                scroll_top: ctx.window_start,
            },
        )
    } else {
        let screen_top = follow_screen_top(ctx.visible_top, lines.len(), state.screen_rows);
        if ctx.visible_top > 0 {
            state.screen_rows = lines.len().saturating_sub(ctx.visible_top);
        }
        (
            screen_top,
            ClipGeometry {
                clip_height: dock.saturating_sub(screen_top),
                content_height: ctx.transcript_end,
                scroll_top: screen_top,
            },
        )
    };

    // Scrollbar (upstream `paintScrollbar` over `getScrollbarGeometry`). With
    // `"always"` the column is reserved and painted whenever the viewport has
    // rows — even when the content fits, where the whole track is thumb
    // (`getContentWidth` reserves the column unconditionally too, see
    // `ScrollbarColumnReserve`). Upstream `isScrollbarVisible` for `"auto"` is
    // exactly `contentHeight > viewportHeight && transientScrollbarVisible`:
    // the transient flag is set by the scroll actions (`scrollBy` / `scrollTo`
    // / the wheel) and by the pointer entering the track (`markScrollbarActivity`)
    // and fades after `scrollbarHideDelayMs` (1000 ms, pir's
    // [`SCROLLBAR_LINGER`]) once the pointer leaves. It is NOT a function of
    // the current scroll position — a view left scrolled once the fade passed
    // shows no bar (upstream behavior).
    let transient = state.scrollbar_linger.is_some();
    let painted_bar = scrollbar_geometry(clip, ctx.width, config.scrollbar, false, transient);
    if let Some(geometry) = painted_bar {
        for offset in 0..geometry.track_height {
            let index = screen_base + geometry.track_top + offset;
            let Some(line) = lines.get_mut(index) else {
                continue;
            };
            let is_thumb =
                offset >= geometry.thumb_top && offset < geometry.thumb_top + geometry.thumb_height;
            let cell = if is_thumb {
                // Upstream `isScrollbarActive ? "█" : "┃"`: only the pointer
                // over the track sets the active state (`setScrollbarActive`,
                // see [`AltScreenState::set_scrollbar_hover`]).
                if state.scrollbar_hover {
                    SCROLLBAR_THUMB_ACTIVE
                } else {
                    SCROLLBAR_THUMB
                }
            } else {
                SCROLLBAR_TRACK
            };
            let base = ansi::pad_to_width(
                &ansi::truncate_to_width(line, geometry.column, ""),
                geometry.column,
            );
            *line = format!("{base}{cell}");
        }
    }

    // Jump-to-end indicator (upstream `compositeScrollToEndIndicator`): the
    // transcript clip's last row while the view is scrolled away from its end.
    // Painted under the search box (upstream composites the indicator before
    // the overlays) and clamped at the scrollbar's column so the bar stays
    // visible and clickable (upstream regression #9136).
    state.scroll_to_end_rect = None;
    if ctx.scroll_offset > 0 || state.follow_pinned_at_end {
        let text = scroll_to_end_indicator_text();
        if let Some(rect) = scroll_to_end_indicator_rect(
            clip,
            ctx.width,
            painted_bar.map(|geometry| geometry.column),
            ansi::visible_width(&text),
        ) {
            // The plain text is clipped first and the theme applied after it,
            // so the label's closes always land inside the painted span.
            let clipped = ansi::truncate_to_width(&text, rect.width, "");
            if let Some(line) = lines.get_mut(screen_base + rect.row) {
                *line = composite_columns(
                    line,
                    rect.column,
                    &super::paint_scroll_to_end_label(&clipped),
                );
            }
            state.scroll_to_end_rect = Some(rect);
        }
    }

    // Transcript search box (upstream the `AltScreenSearchComponent` overlay:
    // `top-right`, margin 1): the query + `n/m` on the middle row and the
    // hover-styled prev/next affordances on the bottom rule.
    if state.search.active {
        if let Some(layout) = search_box_layout(ctx.width) {
            paint_search_box(lines, screen_base, &layout, &state.search);
        }
    }

    // Flash message: a reversed line on the last painted row (upstream
    // composites flash entries as reversed lines at the bottom).
    if let Some((message, _, _)) = &state.flash {
        let label = ansi::truncate_to_width(&format!(" {message} "), ctx.width, "");
        let lead = ctx.width.saturating_sub(ansi::visible_width(&label)) / 2;
        let painted = format!("{}\x1b[7m{label}\x1b[27m", " ".repeat(lead));
        if let Some(line) = lines.last_mut() {
            *line = format!(
                "{}{}",
                ansi::truncate_to_width(
                    line,
                    ctx.width.saturating_sub(ansi::visible_width(&painted)),
                    ""
                ),
                painted
            );
        }
    }
}

// ---------------------------------------------------------------------------
// Search box painting + column compositing
// ---------------------------------------------------------------------------

/// Paint one search box (see [`search_box_layout`]) into `lines`, whose screen
/// row `0` is `screen_base`: three rows — top rule, query + `n/m`, bottom rule
/// with the prev/next affordances — at the top-right, one cell inside the
/// screen edge. Rows the frame cannot reach are skipped.
fn paint_search_box(
    lines: &mut [String],
    screen_base: usize,
    layout: &SearchBoxLayout,
    search: &SearchState,
) {
    let result = search.result_text();
    let result_text = if result.is_empty() {
        String::new()
    } else {
        format!("{DIM_OPEN} {result} {DIM_CLOSE}")
    };
    let input_width = layout
        .inner
        .saturating_sub(ansi::visible_width(&result_text));
    let input_display = if search.query.trim().is_empty() {
        format!(
            " {DIM_OPEN}{}{DIM_CLOSE}",
            ansi::truncate_to_width("Find in transcript", input_width.saturating_sub(1), "")
        )
    } else {
        // The tail keeps what was just typed in view; `slice_columns` measures
        // grapheme clusters, so a wide cell is never cut in half.
        let width = input_width.saturating_sub(1);
        let query_width = ansi::visible_width(&search.query);
        let tail = slice_columns(
            &search.query,
            query_width.saturating_sub(width),
            query_width,
        );
        format!(" {tail}")
    };
    let input_padding = " ".repeat(input_width.saturating_sub(ansi::visible_width(&input_display)));
    let content = format!("{input_display}{input_padding}{result_text}");
    let previous = layout
        .previous_label
        .as_deref()
        .map(|text| nav_button_style(text, search.hovered_nav == Some(SearchNav::Previous)))
        .unwrap_or_default();
    let next = layout
        .next_label
        .as_deref()
        .map(|text| nav_button_style(text, search.hovered_nav == Some(SearchNav::Next)))
        .unwrap_or_default();
    let bottom = if layout.previous_label.is_some() {
        // `└` + left rule + gap + buttons + gap + right rule + `┘`
        // (upstream's `outerGapWidth` spaces around `renderedButtons`).
        format!(
            "{BOX_BOTTOM_LEFT}{left_rule} {previous}{separator}{next} {right_rule}{BOX_BOTTOM_RIGHT}",
            left_rule = BOX_HORIZONTAL.to_string().repeat(layout.left_rule),
            right_rule = BOX_HORIZONTAL.to_string().repeat(layout.right_rule),
            separator = layout.separator,
        )
    } else {
        format!(
            "{BOX_BOTTOM_LEFT}{}{BOX_BOTTOM_RIGHT}",
            BOX_HORIZONTAL.to_string().repeat(layout.inner)
        )
    };
    let rows = [
        format!(
            "{BOX_TOP_LEFT}{}{BOX_TOP_RIGHT}",
            BOX_HORIZONTAL.to_string().repeat(layout.inner)
        ),
        format!("{BOX_VERTICAL}{content}{BOX_VERTICAL}"),
        bottom,
    ];
    for (offset, text) in rows.iter().enumerate() {
        if let Some(line) = lines.get_mut(screen_base + layout.top + offset) {
            *line = composite_columns(line, layout.left, text);
        }
    }
}

/// Upstream `searchNavigationButtonStyle(text, hovered)`: the interactive
/// renderer styles a hovered button with `theme.underline(text)`.
fn nav_button_style(text: &str, hovered: bool) -> String {
    if hovered {
        with_theme(|theme| theme.underline(text))
    } else {
        text.to_string()
    }
}

/// Replace visible columns `[start, start + width(replacement))` of an ANSI
/// line, keeping the cells before and after it (upstream `compositeTuiLine`);
/// the line's visible width is preserved, so a short source row is padded.
/// Escape sequences left of the cut are not re-opened — the tail carries the
/// source's own codes from the cut onward, like the scrollbar painter's
/// truncation.
fn composite_columns(line: &str, start: usize, replacement: &str) -> String {
    let line_width = ansi::visible_width(line);
    let mut out = ansi::truncate_to_width(line, start, "");
    let head_width = ansi::visible_width(&out);
    if head_width < start {
        out.push_str(&" ".repeat(start - head_width));
    }
    out.push_str(replacement);
    let end = start + ansi::visible_width(replacement);
    if end < line_width {
        out.push_str(&slice_from_column(line, end));
    }
    let out_width = ansi::visible_width(&out);
    if out_width < line_width {
        out.push_str(&" ".repeat(line_width - out_width));
    }
    out
}

/// The ANSI line's cells at or after visible column `skip`; grapheme clusters
/// are kept whole and `\t` counts as the three cells the corpus model gives it.
fn slice_from_column(line: &str, skip: usize) -> String {
    if skip == 0 {
        return line.to_string();
    }
    let mut out = String::new();
    let mut col = 0usize;
    let mut chars = line.chars().peekable();
    while let Some(c) = chars.next() {
        if c == '\x1b' {
            let mut seq = String::from("\x1b");
            if chars.peek() == Some(&'[') {
                seq.push(chars.next().unwrap_or('\x1b'));
                for ch in chars.by_ref() {
                    seq.push(ch);
                    if ('@'..='~').contains(&ch) {
                        break;
                    }
                }
            } else if matches!(chars.peek(), Some(']') | Some('_')) {
                seq.push(chars.next().unwrap_or('\x1b'));
                let mut prev = '\0';
                for ch in chars.by_ref() {
                    seq.push(ch);
                    if ch == '\x07' || (prev == '\x1b' && ch == '\\') {
                        break;
                    }
                    prev = ch;
                }
            }
            if col >= skip {
                out.push_str(&seq);
            }
            continue;
        }
        let mut run = String::new();
        run.push(c);
        while let Some(&next_char) = chars.peek() {
            if next_char == '\x1b' {
                break;
            }
            run.push(next_char);
            chars.next();
        }
        for cluster in UnicodeSegmentation::graphemes(run.as_str(), true) {
            let width = if cluster == "\t" {
                3
            } else {
                ansi::grapheme_width(cluster)
            };
            if col >= skip {
                out.push_str(cluster);
            }
            // L13: no `.max(1)` clamp. `ansi::visible_width` (the frame's layout
            // truth, and `osc8_link_at_column`'s walk) gives a zero-width
            // cluster 0 cells; clamping here shifted every later column by
            // one, so a match/selection painted one cell to the right of the
            // cell the same line reported for clicks.
            col += width;
        }
    }
    out
}

// ---------------------------------------------------------------------------
// Selection text extraction
// ---------------------------------------------------------------------------
