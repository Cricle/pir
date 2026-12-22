use super::*;

/// One prefixed, padded, background-painted box row, written into a pooled
/// canvas row: the exact bytes
/// `theme.bg(color, &pad_prefixed_to_width(prefix, text, width))` produces.
/// The previous shape built that padded `String` (two full `width`-sized
/// allocations plus one extra copy inside `Theme::bg`) per painted visual
/// line of every block, every frame, and the frame path then copied it into a
/// canvas row and dropped it.
pub(crate) fn push_painted_row(
    out: &mut Rows<'_>,
    open: &str,
    close: &str,
    prefix: &str,
    text: &str,
    width: usize,
) {
    out.push("");
    let row = out.line_mut();
    row.push_str(open);
    // Width of the prefixed text alone, exactly what `pad_prefixed_to_width`
    // measures before it pads (the paint opener is not measured).
    let body = row.len();
    row.push_str(prefix);
    row.push_str(text);
    let pad = width.saturating_sub(visible_width(&row[body..]));
    row.reserve(pad);
    for _ in 0..pad {
        row.push(' ');
    }
    row.push_str(close);
}

/// The blank box row (`theme.bg(color, &" ".repeat(width))`) written into a
/// pooled canvas row — no throwaway `" ".repeat(width)` buffer and no
/// per-frame row `String`.
pub(crate) fn push_painted_blank_row(out: &mut Rows<'_>, open: &str, close: &str, width: usize) {
    out.push("");
    let row = out.line_mut();
    row.push_str(open);
    row.reserve(width);
    for _ in 0..width {
        row.push(' ');
    }
    row.push_str(close);
}

/// [`crate::ansi::pad_prefixed_to_width`] written into a pooled canvas row: the
/// prefix and text are concatenated into the row and the padding is measured on
/// those identical bytes.
pub(crate) fn push_prefixed_row(out: &mut Rows<'_>, prefix: &str, text: &str, width: usize) {
    out.push("");
    let row = out.line_mut();
    row.push_str(prefix);
    row.push_str(text);
    let pad = width.saturating_sub(visible_width(row.as_str()));
    row.reserve(pad);
    for _ in 0..pad {
        row.push(' ');
    }
}

/// `keyHint("app.tools.expand", description)` (keybinding-hints.ts:40-42):
/// dim key text followed by the muted description.
pub(crate) fn expand_key_hint(theme: &crate::theme::Theme, description: &str) -> String {
    format!(
        "{}{}",
        theme.fg(ThemeColor::Dim, "ctrl+o"),
        theme.fg(ThemeColor::Muted, &format!(" {description}"))
    )
}

/// `... (N more lines, ctrl+o to expand)` (tool-execution.ts:157).
pub(crate) fn more_lines_hint(theme: &crate::theme::Theme, skipped: usize) -> String {
    format!(
        "{} {}{}",
        theme.fg(ThemeColor::Muted, &format!("... ({skipped} more lines,")),
        super::expand_key_hint(theme, "to expand"),
        theme.fg(ThemeColor::Muted, ")")
    )
}

/// `... (N earlier lines, ctrl+o to expand)` (renderers/bash.ts:77-79).
pub(crate) fn earlier_lines_hint(theme: &crate::theme::Theme, skipped: usize) -> String {
    format!(
        "{} {}{}",
        theme.fg(ThemeColor::Muted, &format!("... ({skipped} earlier lines,")),
        super::expand_key_hint(theme, "to expand"),
        theme.fg(ThemeColor::Muted, ")")
    )
}

/// `... (N earlier entries, <load-key> to load)` — PIR-TUI-027: the transcript
/// window materializes a bounded tail of a huge session (see
/// [`crate::terminal::regular_window_start`] /
/// `TRANSCRIPT_WINDOW_MAX_ENTRIES`), and the rows above that window used to
/// disappear SILENTLY: the visible head jumped forward with no indication that
/// older entries still exist. This row is painted above the first materialized
/// entry so the truncation is honest (PROTOCOL v8: no performance win may
/// discard visible information without telling the user), and `skipped` is the
/// window's absolute start index — the exact number of entries not on screen.
///
/// `load_key` is the resolved chord that loads/targets older history
/// (`tui.altScreen.top` in fullscreen, "scroll up" in regular mode); `None`
/// falls back to the mode-independent wording so the row never names a key
/// that does not exist in the current mode.
pub fn transcript_truncation_hint(
    theme: &crate::theme::Theme,
    skipped: usize,
    load_key: Option<&str>,
) -> String {
    let noun = if skipped == 1 { "entry" } else { "entries" };
    let head = theme.fg(
        ThemeColor::Muted,
        &format!("... ({skipped} earlier {noun},"),
    );
    match load_key.filter(|key| !key.is_empty()) {
        Some(key) => format!(
            "{} {}{}{}",
            head,
            theme.fg(ThemeColor::Dim, key),
            theme.fg(ThemeColor::Muted, " to load"),
            theme.fg(ThemeColor::Muted, ")"),
        ),
        None => format!(
            "{} {}",
            head,
            theme.fg(ThemeColor::Muted, "scroll up to load)"),
        ),
    }
}
