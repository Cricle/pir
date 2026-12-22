use super::*;

/// The prompt-start marker pir can see in a rendered frame: the `userMessageBg`
/// background code the user-message box paints on every one of its rows.
///
/// Upstream anchors prompts on the OSC 133 `A` zone the user-message component
/// prepends to its first line (`user-message.ts` `OSC133_ZONE_START`) and
/// `scrollToPrompt` tests each scroll-content line with
/// `OSC133_PROMPT_START = /^\x1b\]133;A(?:\x07|\x1b\\)/`
/// (`tui-alt-screen.ts:75`). pir's transcript never emits OSC 133 zones, so the
/// nearest *existing* anchor is the user-message block's background paint
/// (`messages.rs` `UserMessageComponent` → `BoxContainer`, which the render
/// path prefixes to the whole line): the first row of a maximal run of rows
/// opening with that code is the prompt start, matching the row upstream marks
/// `A` on. A theme that paints no `userMessageBg` yields no background anchor;
/// rows carrying an upstream OSC 133 zone still match, and without either the
/// actions no-op, like upstream lines whose zones were stripped for a terminal
/// without OSC 133 support.
fn user_message_bg_prefix() -> String {
    // `Theme::bg` wraps the text between the background code and its reset;
    // the sentinel isolates the opening code from the closing one.
    let painted = with_theme(|theme| theme.bg(ThemeColor::UserMessageBg, "\u{1}"));
    match painted.split('\u{1}').next() {
        // Only a real background code marks a block: a theme without the key
        // resolves to a bare reset, which would otherwise match every row.
        Some(prefix) if prefix.starts_with("\x1b[48") => prefix.to_string(),
        _ => String::new(),
    }
}

/// Whether a rendered line starts a user message (upstream `scrollToPrompt`'s
/// per-row test, on the anchors pir can see).
fn is_prompt_start(line: &str, bg_prefix: &str) -> bool {
    line.starts_with(OSC133_PROMPT_START) || (!bg_prefix.is_empty() && line.starts_with(bg_prefix))
}

/// Absolute rows of the frame that start a user message (upstream
/// `scrollToPrompt`'s line scan, on the marker pir has). One row per block:
/// the run's first row, not its continuation rows.
pub fn prompt_start_rows(lines: &[String]) -> Vec<usize> {
    let prefix = user_message_bg_prefix();
    let mut rows = Vec::new();
    let mut in_block = false;
    for (row, line) in lines.iter().enumerate() {
        if is_prompt_start(line, &prefix) {
            if !in_block {
                rows.push(row);
            }
            in_block = true;
        } else {
            in_block = false;
        }
    }
    rows
}

/// Jump to the previous (`direction < 0`) / next semantic prompt, upstream
/// `scrollToPrompt`: step row by row from the current viewport top and stop at
/// the first prompt boundary strictly above/below it, then scroll there
/// (upstream `ScrollView.scrollTo` clamps to `maxScrollTop`, which also
/// re-enables follow-end at the bottom).
///
/// pir's `scroll_offset` counts rows back from the transcript end, so a target
/// row maps to `max - row`; a target at or below the follow position clamps to
/// 0 (live follow), exactly upstream's "scrolled to `maxScrollTop` ⇒ following
/// output". No prompt in that direction leaves the viewport untouched
/// (upstream's scan falls through without scrolling), and the transient
/// scrollbar is marked only when the viewport actually moved (upstream
/// `ScrollView.scrollTo`: `if (moved) markScrollbarActivity()`).
pub(crate) fn scroll_to_prompt(
    core: &mut TuiCore,
    state: &mut AltScreenState,
    dock_height: usize,
    direction: isize,
) {
    let rows = core.rows().max(1);
    let frame_len = core.frame_buffer_length();
    let ViewportGeometry {
        transcript_end,
        max_offset: max,
        ..
    } = viewport_geometry(frame_len, dock_height, rows);
    if max == 0 {
        // The transcript fits the viewport: nothing to scroll to (upstream
        // clamps every `scrollTo` to 0).
        return;
    }
    let current = core.scroll_offset().min(max);
    let current_top = max - current;
    let frame = core.last_frame_lines();
    let transcript = &frame[..transcript_end.min(frame.len())];
    let target = if direction < 0 {
        prompt_start_rows(transcript)
            .into_iter()
            .rev()
            .find(|row| *row < current_top)
    } else {
        prompt_start_rows(transcript)
            .into_iter()
            .find(|row| *row > current_top)
    };
    let Some(target) = target else {
        return;
    };
    let offset = max.saturating_sub(target);
    if offset != current {
        core.set_scroll_offset(offset);
        state.scrollbar_linger = Some(Instant::now());
        // Any scroll clears the search pin (upstream `scrollBy` /
        // `scrollTo` without `disableFollow`).
        state.follow_pinned_at_end = false;
    }
}

// ---------------------------------------------------------------------------
// Frame decoration (search highlight, selection, scrollbar, box, flash)
// ---------------------------------------------------------------------------
