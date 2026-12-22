use super::*;

/// The selected text from the last rendered frame (upstream
/// `getActiveSelectionText`: column-slice each covered row, trim trailing
/// whitespace per row, join with `\n`).
///
/// A row OUTSIDE the frame contributes an empty line instead of failing the
/// whole extraction (upstream `sourceLines[row] ?? ""`,
/// `tui-alt-screen.js:955-961`): the anchor may have been recorded before the
/// frame shrank (a streaming reply being replaced, `/clear`, a session
/// switch) and the copy-on-select verdict must not turn a benign condition
/// into "Copy failed" — the rows that DO exist are still what the user
/// selected and are copied. Only an entirely empty selection is `None`.
pub fn selection_text(frame: &[String], selection: &SelectionSpan) -> Option<String> {
    let mut collected: Vec<String> = Vec::new();
    for (row, _span) in row_span(selection) {
        let line = match frame.get(row) {
            Some(line) => ansi::strip_ansi(line),
            None => String::new(),
        };
        let start = if row == selection.start.0 {
            selection.start.1
        } else {
            0
        };
        let end = if row == selection.end.0 {
            selection.end.1
        } else {
            usize::MAX
        };
        collected.push(slice_columns(&line, start, end).trim_end().to_string());
    }
    let text = collected.join("\n");
    if text.is_empty() {
        None
    } else {
        Some(text)
    }
}

fn row_span(selection: &SelectionSpan) -> impl Iterator<Item = (usize, &SelectionSpan)> {
    (selection.start.0..=selection.end.0).map(move |row| (row, selection))
}

// ---------------------------------------------------------------------------
// Double/triple-click word + line selection (upstream `getWordSelection` /
// `getLineSelection` / `getClickCount`, tui-alt-screen.ts:1188-1276)
// ---------------------------------------------------------------------------

/// The visible width of a segmentation unit, over grapheme clusters (tabs
/// count three cells, like every other column measure in this module).
fn segment_width(text: &str) -> usize {
    UnicodeSegmentation::graphemes(text, true)
        .map(|cluster| {
            if cluster == "\t" {
                3
            } else {
                ansi::grapheme_width(cluster)
            }
        })
        .sum()
}

/// The column range of the word (or word-like run) under `column` on a PLAIN
/// (ANSI-stripped) line — upstream `getWordSelection`: UAX #29 word
/// segments, with letters/digits `selectable`, the
/// [`WORD_SELECTION_JOINERS`] single-character segments joining their
/// neighbours, and only `selectable`+joiner neighbours chaining.
pub fn word_selection_columns(line: &str, column: usize) -> Option<(usize, usize)> {
    struct Segment {
        start: usize,
        end: usize,
        selectable: bool,
        joiner: bool,
    }
    let mut segments: Vec<Segment> = Vec::new();
    let mut start = 0usize;
    for segment in UnicodeSegmentation::split_word_bounds(line) {
        let end = start + segment_width(segment);
        let joiner = WORD_SELECTION_JOINERS.contains(&segment);
        let selectable = joiner || segment.chars().any(|character| character.is_alphanumeric());
        segments.push(Segment {
            start,
            end,
            selectable,
            joiner,
        });
        start = end;
    }
    let clicked = segments
        .iter()
        .position(|segment| column >= segment.start && column < segment.end)?;
    let can_join = |left: &Segment, right: &Segment| {
        left.selectable && right.selectable && (left.joiner || right.joiner)
    };
    let mut selection_start = segments[clicked].start;
    let mut selection_end = segments[clicked].end;
    let mut index = clicked;
    while index > 0 && can_join(&segments[index - 1], &segments[index]) {
        selection_start = segments[index - 1].start;
        index -= 1;
    }
    let mut index = clicked;
    while index + 1 < segments.len() && can_join(&segments[index], &segments[index + 1]) {
        selection_end = segments[index + 1].end;
        index += 1;
    }
    Some((selection_start, selection_end))
}

/// The whole visible line's column range (upstream `getLineSelection`:
/// `col: 0` → `visibleWidth(line)`).
pub fn line_selection_columns(line: &str) -> (usize, usize) {
    (0, ansi::visible_width(line))
}
