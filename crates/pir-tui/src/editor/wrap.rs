use super::*;

// ===========================================================================
// Word wrap — port of upstream `wordWrapLine` (`editor.ts:124-216`) over
// grapheme clusters with registered paste markers atomic.
// ===========================================================================

/// Split a line into word-wrapped `(start, end)` char chunks. Wraps at word
/// boundaries when possible, falling back to cluster-level wrapping for
/// words longer than the available width; registered paste markers are
/// atomic (they only break visually when wider than `max_width`), and no
/// chunk ever splits a grapheme cluster.
pub(crate) fn word_wrap_line(line: &str, max_width: usize, valid_ids: &[usize]) -> Vec<TextChunk> {
    word_wrap_line_inner(line, max_width, valid_ids, true)
}

/// [`word_wrap_line`] with a one-shot recursion flag.
///
/// An over-wide atomic unit is re-wrapped once at cluster granularity. If the
/// result is STILL a single over-wide cluster (a grapheme wider than the whole
/// terminal line — a ZWJ family at width 3), recursing again would repeat the
/// identical call forever: M14 saw a stack overflow. The second pass therefore
/// accepts the overflow and emits the cluster as one chunk (a terminal cannot
/// render any narrower than one grapheme anyway).
fn word_wrap_line_inner(
    line: &str,
    max_width: usize,
    valid_ids: &[usize],
    allow_recurse: bool,
) -> Vec<TextChunk> {
    if line.is_empty() || max_width == 0 {
        return vec![TextChunk { start: 0, end: 0 }];
    }
    let line_width = visible_width(line);
    let chars: Vec<char> = line.chars().collect();
    if line_width <= max_width {
        return vec![TextChunk {
            start: 0,
            end: chars.len(),
        }];
    }

    let segments = atomic_char_segments(&chars, valid_ids);
    // A unit is a registered paste marker when it carries the whole
    // `[paste #N …]` shape (upstream `isPasteMarker`); any other multi-char
    // unit is a plain grapheme cluster.
    let is_marker_unit =
        |unit: &[char]| unit.len() > 1 && Editor::parse_paste_marker(unit, 0).is_some();
    let mut chunks: Vec<TextChunk> = Vec::new();
    let mut current_width = 0usize;
    let mut chunk_start = 0usize;
    // Wrap opportunity: the position after the last whitespace before a
    // non-whitespace unit, or a CJK boundary.
    let mut wrap_opp_index: Option<usize> = None;
    let mut wrap_opp_width = 0usize;

    for (i, (char_index, unit_len)) in segments.iter().copied().enumerate() {
        let unit: String = chars[char_index..char_index + unit_len].iter().collect();
        let unit_width = grapheme_width(&unit);
        let is_marker = is_marker_unit(&chars[char_index..char_index + unit_len]);
        let is_ws = !is_marker && unit.chars().all(char::is_whitespace);

        // Overflow check before advancing (upstream `editor.ts:152-171`).
        if current_width + unit_width > max_width {
            if let Some(opp) = wrap_opp_index {
                if current_width - wrap_opp_width + unit_width <= max_width {
                    // Backtrack to the last wrap opportunity.
                    chunks.push(TextChunk {
                        start: chunk_start,
                        end: opp,
                    });
                    chunk_start = opp;
                    current_width -= wrap_opp_width;
                } else if chunk_start < char_index {
                    // Backtracking would not help: force-break here.
                    chunks.push(TextChunk {
                        start: chunk_start,
                        end: char_index,
                    });
                    chunk_start = char_index;
                    current_width = 0;
                }
            } else if chunk_start < char_index {
                chunks.push(TextChunk {
                    start: chunk_start,
                    end: char_index,
                });
                chunk_start = char_index;
                current_width = 0;
            }
            wrap_opp_index = None;
        }

        if unit_width > max_width && !allow_recurse {
            // Already re-wrapped at cluster granularity and still over-wide:
            // the unit IS one grapheme taller/wider than the terminal line.
            // Emit it whole (the only renderable form) and never recurse.
            if chunk_start < char_index + unit_len {
                chunks.push(TextChunk {
                    start: chunk_start,
                    end: char_index + unit_len,
                });
                chunk_start = char_index + unit_len;
                current_width = 0;
            }
            wrap_opp_index = None;
            continue;
        }

        if unit_width > max_width {
            // Single atomic unit wider than `max_width` (e.g. a paste marker
            // in a narrow terminal): re-wrap it at cluster granularity. The
            // split is purely visual — the unit stays atomic for cursor
            // movement and editing (upstream `editor.ts:173-189`).
            let sub_chunks = word_wrap_line_inner(&unit, max_width, &[], false);
            for sub in &sub_chunks[..sub_chunks.len().saturating_sub(1)] {
                chunks.push(TextChunk {
                    start: char_index + sub.start,
                    end: char_index + sub.end,
                });
            }
            if let Some(last) = sub_chunks.last() {
                chunk_start = char_index + last.start;
                current_width = visible_width(
                    &chars[char_index + last.start..char_index + last.end]
                        .iter()
                        .collect::<String>(),
                );
            }
            wrap_opp_index = None;
            continue;
        }

        // Advance.
        current_width += unit_width;

        // Record wrap opportunity: whitespace followed by non-whitespace
        // (the break point is after the last space), or a boundary where
        // either side is CJK (upstream `editor.ts:194-209`).
        if let Some(&(next_index, next_len)) = segments.get(i + 1) {
            let next_unit = &chars[next_index..next_index + next_len];
            let next_is_marker = is_marker_unit(next_unit);
            let next_is_ws = next_len == 1 && next_unit[0].is_whitespace();
            if is_ws && !next_is_ws {
                wrap_opp_index = Some(next_index);
                wrap_opp_width = current_width;
            } else if !is_ws && !next_is_ws {
                let is_cjk = !is_marker && unit.chars().any(is_cjk_char);
                let next_is_cjk = next_is_marker || next_unit.iter().copied().any(is_cjk_char);
                if is_cjk || next_is_cjk {
                    wrap_opp_index = Some(next_index);
                    wrap_opp_width = current_width;
                }
            }
        }
    }

    // Final chunk.
    chunks.push(TextChunk {
        start: chunk_start,
        end: chars.len(),
    });
    chunks
}

/// CJK character check for wrap opportunities (upstream `cjkBreakRegex`,
/// `utils.ts:54-55`).
pub(crate) fn is_cjk_char(c: char) -> bool {
    // Han, Hiragana, Katakana, Hangul, Bopomofo ranges (script extensions
    // approximated by their principal blocks).
    matches!(c as u32,
        0x2E80..=0x2EFF      // CJK Radicals Supplement
        | 0x2F00..=0x2FDF    // Kangxi Radicals
        | 0x3000..=0x303F    // CJK Symbols and Punctuation (incl. Kana adjuncts)
        | 0x3040..=0x309F    // Hiragana
        | 0x30A0..=0x30FF    // Katakana
        | 0x3105..=0x312F    // Bopomofo
        | 0x3130..=0x318F    // Hangul Compatibility Jamo
        | 0x31A0..=0x31BF    // Bopomofo Extended
        | 0x31F0..=0x31FF    // Katakana Phonetic Extensions
        | 0x3400..=0x4DBF    // CJK Extension A
        | 0x4E00..=0x9FFF    // CJK Unified Ideographs
        | 0xAC00..=0xD7AF    // Hangul Syllables
        | 0xF900..=0xFAFF    // CJK Compatibility Ideographs
        | 0x20000..=0x2A6DF  // CJK Extension B
        | 0x2A700..=0x2EBEF  // CJK Extensions C..F
        | 0x30000..=0x3134F  // CJK Extension G
    )
}
