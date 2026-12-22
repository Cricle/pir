use super::*;

// ===========================================================================
// Word navigation — port of upstream `word-navigation.ts` over a
// Unicode-word-boundary approximation of `Intl.Segmenter` word granularity.
// ===========================================================================

/// One segmentation unit of a line for word navigation.
#[derive(Debug, Clone, Copy)]
pub(crate) struct WordSegment {
    start: usize,
    len: usize,
    word_like: bool,
    /// Registered paste markers are single atomic units (upstream
    /// `isAtomicSegment`).
    atomic: bool,
}

impl WordSegment {
    fn end(&self) -> usize {
        self.start + self.len
    }

    fn is_whitespace(&self, chars: &[char]) -> bool {
        chars[self.start..self.end()]
            .iter()
            .all(|c| c.is_whitespace())
    }
}

/// Word characters — `Intl.Segmenter` word-like runs are letters and digits
/// (CJK runs included; upstream relies on ICU dictionaries to subdivide
/// long CJK runs, which this approximation deliberately does not).
fn is_word_char(c: char) -> bool {
    c.is_alphanumeric()
}

/// The script class of a word-run character for segmentation purposes.
/// `Intl.Segmenter` word granularity never joins an ideographic / kana /
/// Hangul run to a non-CJK one (`漢字abc` → `漢字` + `abc`, `abc漢` →
/// `abc` + `漢`, `한글abc` → `한글` + `abc`), while letters and digits of all
/// non-CJK scripts share one class (`евроabc` stays a single segment). The
/// four CJK classes do not merge with each other either, matching ICU's
/// per-script runs (its dictionary-based sub-segmentation of mixed Japanese
/// runs is not reproduced — see the module notes).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum WordClass {
    Han,
    Hiragana,
    Katakana,
    Hangul,
    Bopomofo,
    Other,
}

/// `Intl.Segmenter` word-run class of a single code point (script blocks per
/// the Unicode `Scripts.txt` blocks ICU uses for word breaking).
pub(crate) fn word_class(c: char) -> WordClass {
    match c as u32 {
        0x2E80..=0x2EFF // CJK Radicals Supplement
        | 0x3005..=0x3007 // ideographic iteration mark / 〆 / 〇
        | 0x3021..=0x3029 // Hangzhou numerals
        | 0x3038..=0x303B
        | 0x3400..=0x4DBF // CJK Extension A
        | 0x4E00..=0x9FFF // CJK Unified Ideographs
        | 0xF900..=0xFAFF // CJK Compatibility Ideographs
        | 0x20000..=0x2FA1F // CJK Extensions B-F
        | 0x30000..=0x323AF // CJK Extensions G-H
        => WordClass::Han,
        0x3041..=0x309F => WordClass::Hiragana,
        0x30A0..=0x30FF | 0x31F0..=0x31FF | 0xFF66..=0xFF9F => WordClass::Katakana,
        0x1100..=0x11FF | 0x3130..=0x318F | 0xA960..=0xA97F | 0xAC00..=0xD7A3 | 0xD7B0..=0xD7FF => {
            WordClass::Hangul
        }
        0x3100..=0x312F | 0x31A0..=0x31BF => WordClass::Bopomofo,
        _ => WordClass::Other,
    }
}

/// `MidLetter` / `MidNumLet` connectors: they stay INSIDE a word run only
/// when flanked by word characters on both sides (verified against
/// `Intl.Segmenter`: `foo.bar`, `src/main.rs`, `can't`, `foo:bar`, `a·b` are
/// single word segments, while `e-mail` splits at the hyphen and `a_.b`
/// splits after the underscore).
fn is_mid_connector(c: char) -> bool {
    matches!(c, '.' | '\'' | '\u{2019}' | ':' | '\u{00B7}')
}

/// `ExtendNumLet` (UAX #29): `_` joins a non-CJK word run on either side, so
/// `_abc`, `abc_` and `a_b` are single word-like segments upstream. It does
/// not join a word character across an ideographic boundary (`漢_abc`
/// segments as `漢` + `_abc`).
fn is_extend_num_let(c: char) -> bool {
    c == '_'
}

/// Where a word-like run starts at cluster `index`, and its script class:
/// at a word character, or at an `ExtendNumLet` that joins the non-CJK word
/// cluster after it (`_abc` is one word-like segment upstream, UAX #29
/// WB13a). `None` when the cluster opens a punctuation or whitespace run.
fn word_run_start(chars: &[char], spans: &[(usize, usize)], index: usize) -> Option<WordClass> {
    let (start, len) = spans[index];
    if is_word_cluster(&chars[start..start + len]) {
        return Some(word_class(chars[start]));
    }
    if len == 1 && is_extend_num_let(chars[start]) {
        if let Some(&(next_start, next_len)) = spans.get(index + 1) {
            if is_word_cluster(&chars[next_start..next_start + next_len]) {
                let class = word_class(chars[next_start]);
                if class == WordClass::Other {
                    return Some(class);
                }
            }
        }
    }
    None
}

/// A grapheme cluster continues a word run when its base character is
/// alphanumeric and every following code point is an ignored joiner
/// (`Extend`/`Format`, UAX #29 WB4) — so `e` + U+0301, `1` + VS16 + U+20E3
/// and `a` + ZWJ + `b` stay inside the word, while emoji clusters (whose
/// base is not a word character) form their own non-word segment, matching
/// `Intl.Segmenter` word granularity.
fn is_word_cluster(cluster: &[char]) -> bool {
    match cluster.split_first() {
        Some((first, rest)) => {
            is_word_char(*first) && rest.iter().all(|c| crate::ansi::is_word_joiner(*c))
        }
        None => false,
    }
}

/// ASCII punctuation that forms a navigation boundary inside a word-like
/// segment (upstream `PUNCTUATION_REGEX`, `utils.ts:1006`).
fn is_nav_punctuation(c: char) -> bool {
    matches!(
        c,
        '(' | ')'
            | '{'
            | '}'
            | '['
            | ']'
            | '<'
            | '>'
            | '.'
            | ','
            | ';'
            | ':'
            | '\''
            | '"'
            | '!'
            | '?'
            | '+'
            | '-'
            | '='
            | '*'
            | '/'
            | '\\'
            | '|'
            | '&'
            | '%'
            | '^'
            | '$'
            | '#'
            | '@'
            | '~'
            | '`'
    )
}

/// Segment `chars` into whitespace / punctuation / word-like runs at
/// grapheme-cluster granularity, with registered paste markers merged into
/// single atomic segments (upstream `segmentWithMarkers`, `editor.ts:49-101`,
/// at word granularity — the cluster is the unit the segmenter never splits).
pub(crate) fn word_segments(chars: &[char], valid_ids: &[usize]) -> Vec<WordSegment> {
    let text: String = chars.iter().collect();
    let spans = grapheme_spans(&text);
    let cluster_at = |index: usize| -> &[char] {
        let (start, len) = spans[index];
        &chars[start..start + len]
    };
    let mut segments: Vec<WordSegment> = Vec::new();
    let mut index = 0;
    while index < spans.len() {
        let (start, len) = spans[index];
        // Registered paste markers are atomic units.
        if chars[start] == '[' {
            if let Some(marker) = Editor::parse_paste_marker(chars, start) {
                if valid_ids.contains(&marker.id) {
                    segments.push(WordSegment {
                        start,
                        len: marker.len,
                        word_like: true,
                        atomic: true,
                    });
                    index += 1;
                    while index < spans.len() && spans[index].0 < start + marker.len {
                        index += 1;
                    }
                    continue;
                }
            }
        }
        if cluster_at(index).iter().all(|c| c.is_whitespace()) {
            let mut end = start + len;
            let mut next = index + 1;
            while next < spans.len() && cluster_at(next).iter().all(|c| c.is_whitespace()) {
                end = spans[next].0 + spans[next].1;
                next += 1;
            }
            segments.push(WordSegment {
                start,
                len: end - start,
                word_like: false,
                atomic: false,
            });
            index = next;
        } else if let Some(run_class) = word_run_start(chars, &spans, index) {
            // A word-like run never crosses the boundary between an
            // ideographic/kana/Hangul run and a non-CJK one, and `_` only
            // joins non-CJK runs (`Intl.Segmenter` word granularity).
            let mut end = start + len;
            let mut next = index + 1;
            while next < spans.len() {
                let (next_start, next_len) = spans[next];
                if is_word_cluster(cluster_at(next)) {
                    if word_class(chars[next_start]) != run_class {
                        break;
                    }
                    end = next_start + next_len;
                    next += 1;
                    continue;
                }
                // `ExtendNumLet` joins a non-CJK run on either side
                // (`_abc`, `abc_`, `a_b` — UAX #29 WB13a/WB13b).
                if next_len == 1 && is_extend_num_let(chars[next_start]) {
                    if run_class == WordClass::Other {
                        end = next_start + 1;
                        next += 1;
                        continue;
                    }
                    break;
                }
                // A `MidLetter`/`MidNumLet` connector stays inside the run
                // only when a word character precedes it and a word cluster
                // of the same class follows (`foo.bar`, `src/main.rs`;
                // `a_.b` and `漢.abc` split at the connector).
                if next_len == 1
                    && is_mid_connector(chars[next_start])
                    && run_class == WordClass::Other
                    && end > start
                    && is_word_char(chars[end - 1])
                {
                    if let Some(&(after_start, after_len)) = spans.get(next + 1) {
                        if is_word_cluster(&chars[after_start..after_start + after_len])
                            && word_class(chars[after_start]) == run_class
                        {
                            end = after_start + after_len;
                            next += 2;
                            continue;
                        }
                    }
                }
                break;
            }
            segments.push(WordSegment {
                start,
                len: end - start,
                word_like: true,
                atomic: false,
            });
            index = next;
        } else {
            // Punctuation run (non-word, non-whitespace) at cluster
            // granularity; a registered marker terminates the run.
            let mut end = start + len;
            let mut next = index + 1;
            while next < spans.len() {
                let (next_start, next_len) = spans[next];
                if cluster_at(next).iter().all(|c| c.is_whitespace())
                    || is_word_cluster(cluster_at(next))
                {
                    break;
                }
                if chars[next_start] == '[' {
                    if let Some(marker) = Editor::parse_paste_marker(chars, next_start) {
                        if valid_ids.contains(&marker.id) {
                            break;
                        }
                    }
                }
                end = next_start + next_len;
                next += 1;
            }
            segments.push(WordSegment {
                start,
                len: end - start,
                word_like: false,
                atomic: false,
            });
            index = next;
        }
    }
    segments
}

/// Find the cursor position after moving one word backward from `cursor` —
/// port of upstream `findWordBackward` (`word-navigation.ts:22-70`):
/// trailing whitespace is skipped, then one word-like segment (stopping
/// after its last embedded ASCII punctuation character), punctuation run or
/// atomic marker.
pub(crate) fn find_word_backward(chars: &[char], cursor: usize, valid_ids: &[usize]) -> usize {
    if cursor == 0 {
        return 0;
    }
    let cursor = cursor.min(chars.len());
    let before = &chars[..cursor];
    let mut segments = word_segments(before, valid_ids);
    let mut new_cursor = cursor;

    // Skip trailing whitespace.
    while let Some(last) = segments.last() {
        if last.atomic || !last.is_whitespace(before) {
            break;
        }
        new_cursor -= last.len;
        segments.pop();
    }
    let Some(last) = segments.last().copied() else {
        return new_cursor;
    };
    if last.atomic {
        // Skip one atomic segment.
        new_cursor -= last.len;
    } else if last.word_like {
        // Skip inside one word-like segment, preserving ASCII punctuation
        // boundaries.
        let segment = &before[last.start..last.end()];
        match segment.iter().rposition(|c| is_nav_punctuation(*c)) {
            None => new_cursor -= last.len,
            Some(pos) => new_cursor -= last.len - (pos + 1),
        }
    } else {
        // Skip the non-word non-whitespace run (punctuation).
        while let Some(last) = segments.last().copied() {
            if last.atomic || last.word_like || last.is_whitespace(before) {
                break;
            }
            new_cursor -= last.len;
            segments.pop();
        }
    }
    new_cursor
}

/// Find the cursor position after moving one word forward from `cursor` —
/// port of upstream `findWordForward` (`word-navigation.ts:78-117`):
/// leading whitespace is skipped, then one word-like segment (stopping at
/// its first embedded ASCII punctuation character), punctuation run or
/// atomic marker.
pub(crate) fn find_word_forward(chars: &[char], cursor: usize, valid_ids: &[usize]) -> usize {
    if cursor >= chars.len() {
        return chars.len();
    }
    let after = &chars[cursor..];
    let segments = word_segments(after, valid_ids);
    let mut new_cursor = cursor;
    let mut index = 0;

    // Skip leading whitespace.
    while index < segments.len() && !segments[index].atomic && segments[index].is_whitespace(after)
    {
        new_cursor += segments[index].len;
        index += 1;
    }
    if index >= segments.len() {
        return new_cursor;
    }
    let seg = segments[index];
    if seg.atomic {
        // Skip one atomic segment.
        new_cursor += seg.len;
    } else if seg.word_like {
        // Skip inside one word-like segment, preserving ASCII punctuation
        // boundaries.
        let segment = &after[seg.start..seg.end()];
        new_cursor += segment
            .iter()
            .position(|c| is_nav_punctuation(*c))
            .unwrap_or(seg.len);
    } else {
        // Skip the non-word non-whitespace run (punctuation).
        while index < segments.len() {
            let seg = segments[index];
            if seg.atomic || seg.word_like || seg.is_whitespace(after) {
                break;
            }
            new_cursor += seg.len;
            index += 1;
        }
    }
    new_cursor
}

/// Grapheme-cluster segmentation with registered paste markers as single
/// atomic units (upstream `this.segment(text, "grapheme")` marker
/// awareness); every unit is one cluster, returned as a `(start, len)`
/// char span. Multi-char clusters are the units vertical movement snaps to
/// (`editor.ts:1518-1558`); single-char clusters need no snapping.
pub(crate) fn atomic_char_segments(chars: &[char], valid_ids: &[usize]) -> Vec<(usize, usize)> {
    let text: String = chars.iter().collect();
    let spans = grapheme_spans(&text);
    let mut units = Vec::with_capacity(spans.len());
    let mut index = 0;
    while index < spans.len() {
        let (start, len) = spans[index];
        if chars[start] == '[' {
            if let Some(marker) = Editor::parse_paste_marker(chars, start) {
                if valid_ids.contains(&marker.id) {
                    units.push((start, marker.len));
                    index += 1;
                    while index < spans.len() && spans[index].0 < start + marker.len {
                        index += 1;
                    }
                    continue;
                }
            }
        }
        units.push((start, len));
        index += 1;
    }
    units
}
/// The visual line containing the cursor (upstream `findCurrentVisualLine`,
/// `editor.ts:1888-1892`).
pub(crate) fn find_current_visual_line(visual_lines: &[VisualLine], state: &EditorState) -> usize {
    Editor::find_visual_line_at(visual_lines, state.cursor_line, state.cursor_col)
}
