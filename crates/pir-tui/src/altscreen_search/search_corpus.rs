use super::*;

/// Per-char case canonicalization with ES `iu` semantics (upstream's
/// `new RegExp(…, "giu")` uses `Canonicalize`, ES2015 21.2.2.8.2): uppercase
/// the code point, then lowercase the single resulting code point; a
/// multi-code-point result leaves the character unchanged. The extra
/// `ch > 0x7F && upper < 0x80` rule keeps look-alikes such as KELVIN SIGN
/// (U+212A) and LONG S (U+017F) from matching ASCII `k`/`s`.
fn fold_case_char(c: char) -> char {
    if c.is_ascii() {
        return c.to_ascii_lowercase();
    }
    let mut upper_chars = c.to_uppercase();
    let Some(upper) = upper_chars.next() else {
        return c;
    };
    if upper_chars.next().is_some() {
        return c;
    }
    if (c as u32) > 0x7F && (upper as u32) < 0x80 {
        return c;
    }
    let mut lower_chars = upper.to_lowercase();
    let Some(lower) = lower_chars.next() else {
        return c;
    };
    if lower_chars.next().is_some() {
        return c;
    }
    lower
}

/// [`fold_case_char`] over a whole string (the query side).
pub(crate) fn fold_case(text: &str) -> String {
    if text.is_ascii() {
        return text.to_ascii_lowercase();
    }
    text.chars().map(fold_case_char).collect()
}

/// One step in the folded-byte → original-byte mapping: from folded byte
/// offset [`FoldFixup::folded_pos`] onward the original byte offset is
/// `folded_pos + delta` (until the next entry). Only a character whose folded
/// form changes its UTF-8 length produces one, so the table is empty for every
/// corpus whose characters fold to the same length — ASCII, box drawing, CJK,
/// bullets and emoji included. The old representation stored one `u32` per
/// folded byte (4 bytes per corpus byte) whenever ANY row was non-ASCII.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct FoldFixup {
    pub(crate) folded_pos: u32,
    pub(crate) delta: i64,
}

/// [`FoldFixup`] values applicable at folded byte offset `folded_pos` (the
/// last step whose position is at or before it; `0` before the first).
fn fixup_delta(fixups: &[FoldFixup], folded_pos: usize) -> i64 {
    let index = fixups.partition_point(|fixup| fixup.folded_pos as usize <= folded_pos);
    if index == 0 {
        0
    } else {
        fixups[index - 1].delta
    }
}

/// Case-fold `text` and record only the length-changing folds as fixups.
/// The folded string is byte-identical to the old `Vec<u32>`-per-byte
/// implementation; the fixup table replaces the per-byte map with at most one
/// entry per length-changing character (see [`FoldFixup`]).
fn fold_case_with_fixups(text: &str) -> (String, Option<Vec<FoldFixup>>) {
    #[cfg(test)]
    FOLDED_BYTES.with(|bytes| bytes.set(bytes.get() + text.len() as u64));
    if text.is_ascii() {
        return (text.to_ascii_lowercase(), None);
    }
    let mut folded = String::with_capacity(text.len());
    let mut fixups: Vec<FoldFixup> = Vec::new();
    let mut delta: i64 = 0;
    for c in text.chars() {
        let mapped = fold_case_char(c);
        folded.push(mapped);
        let previous = delta;
        delta += c.len_utf8() as i64 - mapped.len_utf8() as i64;
        if delta != previous {
            // The new delta applies from the NEXT character's folded start, so
            // the character that folded shorter/longer still maps exactly.
            fixups.push(FoldFixup {
                folded_pos: folded.len() as u32,
                delta,
            });
        }
    }
    (
        folded,
        if fixups.is_empty() {
            None
        } else {
            Some(fixups)
        },
    )
}

// Folded bytes produced since process start (test seam: a splice must fold
// only the changed tail, never the whole corpus). Thread-local so parallel
// tests do not observe each other's folding.
#[cfg(test)]
thread_local! {
    pub(crate) static FOLDED_BYTES: std::cell::Cell<u64> = const { std::cell::Cell::new(0) };
}

/// Stable identity of a match across re-searches (upstream
/// `getAltScreenSearchMatchKey`).
pub fn match_key(matched: &SearchMatch) -> String {
    match (matched.segments.first(), matched.segments.last()) {
        (Some(first), Some(last)) => format!(
            "{}:{}:{}:{}",
            first.row, first.start_col, last.row, last.end_col
        ),
        _ => String::new(),
    }
}

impl CachedSearchRow {
    pub(crate) fn parse(line: &str) -> Self {
        Self {
            raw: line.into(),
            runs: parse_search_runs(line),
        }
    }

    pub(crate) fn unchanged(&self, line: &str) -> bool {
        self.raw.as_ref() == line
    }
}

/// Strip ANSI and split one line into its maximal non-space runs.
fn parse_search_runs(line: &str) -> Vec<CachedSearchRun> {
    let plain = ansi::strip_ansi(line);
    let mut runs = Vec::new();
    let mut column = 0usize;
    let mut chars = plain.chars().peekable();
    while let Some(c) = chars.next() {
        if c == ' ' || c == '\t' {
            column += if c == '\t' { 3 } else { 1 };
            continue;
        }
        // One non-space run per span (upstream fast path: rendered
        // transcripts are overwhelmingly ASCII, so runs are indexed whole
        // instead of allocating one mapping per cell).
        let mut run = String::new();
        run.push(c);
        let mut run_width = UnicodeWidthChar::width(c).unwrap_or(0).max(1);
        while let Some(&next) = chars.peek() {
            if next == ' ' || next == '\t' {
                break;
            }
            run.push(next);
            chars.next();
            run_width += UnicodeWidthChar::width(next).unwrap_or(0).max(1);
        }
        let linear_columns = run.is_ascii();
        let folded_len = if linear_columns {
            run.len()
        } else {
            run.chars().map(|c| fold_case_char(c).len_utf8()).sum()
        };
        runs.push(CachedSearchRun {
            text: run,
            folded_len,
            start_col: column,
            width: run_width,
            linear_columns,
        });
        column += run_width;
    }
    runs
}

/// Assemble cached row parses into the flattened corpus. Runs are maximal, so
/// every gap (inside a row or across rows) collapses to exactly one separator
/// before each run except the first — the whitespace rule the previous
/// single-pass builder applied.
pub(crate) fn assemble_search_corpus(rows: &[CachedSearchRow]) -> SearchCorpus {
    let mut corpus = SearchCorpus::default();
    for (row, cached) in rows.iter().enumerate() {
        for run in &cached.runs {
            if !corpus.text.is_empty() {
                corpus.text.push(' ');
            }
            let text_start = corpus.text.len();
            corpus.text.push_str(&run.text);
            corpus.spans.push(CorpusSpan {
                text_start,
                text_end: corpus.text.len(),
                row,
                start_col: run.start_col,
                end_col: run.start_col + run.width,
                linear_columns: run.linear_columns,
            });
        }
    }
    let (folded, fixups) = fold_case_with_fixups(&corpus.text);
    corpus.lower = folded;
    corpus.fold_fixups = fixups;
    corpus
}

/// Byte lengths of the joined (single-space-separated) run text of `rows`,
/// in both the original and the case-folded form.
fn joined_block_lens(rows: &[CachedSearchRow]) -> (usize, usize) {
    let mut text_len = 0usize;
    let mut lower_len = 0usize;
    for row in rows {
        for run in &row.runs {
            if text_len != 0 {
                text_len += 1;
                lower_len += 1;
            }
            text_len += run.text.len();
            lower_len += run.folded_len;
        }
    }
    (text_len, lower_len)
}

/// Join the runs of `rows` with the corpus' single-space rule (no leading or
/// trailing separator).
fn joined_block_text(rows: &[CachedSearchRow]) -> String {
    let (text_len, _) = joined_block_lens(rows);
    let mut text = String::with_capacity(text_len);
    for row in rows {
        for run in &row.runs {
            if !text.is_empty() {
                text.push(' ');
            }
            text.push_str(&run.text);
        }
    }
    text
}

/// Append the [`CorpusSpan`]s of `rows` at `row_offset` to `spans`, advancing
/// `cursor` exactly like [`assemble_search_corpus`] does.
fn append_row_spans(
    spans: &mut Vec<CorpusSpan>,
    cursor: &mut usize,
    rows: &[CachedSearchRow],
    row_offset: usize,
) {
    for (index, row) in rows.iter().enumerate() {
        for run in &row.runs {
            if *cursor != 0 {
                *cursor += 1;
            }
            let text_start = *cursor;
            *cursor += run.text.len();
            spans.push(CorpusSpan {
                text_start,
                text_end: *cursor,
                row: row_offset + index,
                start_col: run.start_col,
                end_col: run.start_col + run.width,
                linear_columns: run.linear_columns,
            });
        }
    }
}

/// Copy the fold steps that belong to an UNCHANGED block into corpus
/// coordinates. The block's bytes are unchanged but both of its start offsets
/// move when the preceding middle grows/shrank, so a step's folded position
/// shifts by `new_start - old_start` and its delta by the difference between
/// the original-text shift and that folded shift. Steps in
/// `(old_start, old_start + lower_len]` are the block's own (the one at the
/// block start was produced by the dropped preceding character, and the fresh
/// preceding block supplies that delta instead).
fn copy_block_fixups(
    out: &mut Vec<FoldFixup>,
    old: &[FoldFixup],
    old_start: usize,
    old_text_start: usize,
    lower_len: usize,
    new_start: usize,
    new_text_start: usize,
) {
    if lower_len == 0 {
        return;
    }
    let old_end = old_start + lower_len;
    let pos_shift = new_start as i64 - old_start as i64;
    let delta_shift = new_text_start as i64 - old_text_start as i64 - pos_shift;
    out.extend(
        old.iter()
            .filter(|fixup| {
                let pos = fixup.folded_pos as usize;
                pos > old_start && pos <= old_end
            })
            .map(|fixup| FoldFixup {
                folded_pos: (fixup.folded_pos as i64 + pos_shift) as u32,
                delta: fixup.delta + delta_shift,
            }),
    );
}

impl SearchCorpus {
    /// Translate a folded byte offset back to the ORIGINAL corpus byte offset.
    /// Only character boundaries are ever queried (a needle is a sequence of
    /// complete encoded chars, so a match starts and ends on one); for those
    /// this returns exactly what the old per-folded-byte `u32` map returned,
    /// including `text.len()` for the end of the corpus.
    pub(crate) fn original_offset(&self, folded_pos: usize) -> usize {
        match &self.fold_fixups {
            None => folded_pos,
            Some(fixups) => (folded_pos as i64 + fixup_delta(fixups, folded_pos)) as usize,
        }
    }

    /// Splice a changed middle row range into the corpus, reusing the text,
    /// folded haystack and fold offsets of the unchanged prefix and suffix
    /// rows (PIR-TUI-011: a windowed band slide usually drops or prepends
    /// whole rows, so re-folding the multi-MB band per keystroke was the
    /// search latency). `old_rows` still includes the old middle;
    /// `new_middle` replaces rows `[prefix .. old_len - suffix)`.
    /// Splice a changed row range into the corpus, reusing the text, folded
    /// haystack and fold offsets of the unchanged prefix and of an unchanged
    /// old block that reappears near the tail of the new frame. `new_middle`
    /// replaces the old rows between the prefix and that block, and `new_tail`
    /// (rows after the reused block) is folded fresh: a windowed band slide is
    /// usually `[prefix][new page][old tail block][new status rows]`, and the
    /// bottom status rows change on every wall-clock tick (PIR-TUI-011).
    pub(crate) fn splice(
        &mut self,
        old_rows: &[CachedSearchRow],
        prefix: usize,
        suffix_start: usize,
        suffix_len: usize,
        new_middle: &[CachedSearchRow],
        new_tail: &[CachedSearchRow],
    ) {
        let trace = crate::search_trace::Timer::new();
        let old_len = old_rows.len();
        let prefix_rows = &old_rows[..prefix];
        let suffix_rows = &old_rows[suffix_start..suffix_start + suffix_len];
        let (prefix_text_len, prefix_lower_len) = joined_block_lens(prefix_rows);
        let (suffix_text_len, suffix_lower_len) = joined_block_lens(suffix_rows);
        // The reused block may be followed by old rows that are being dropped
        // (e.g. the previous tick row); the block still starts this far into
        // the old corpus.
        let (old_after_text_len, old_after_lower_len) =
            joined_block_lens(&old_rows[suffix_start..]);
        let middle_text = joined_block_text(new_middle);
        let tail_text = joined_block_text(new_tail);
        let (middle_lower, middle_fixups) = fold_case_with_fixups(&middle_text);
        let (tail_lower, tail_fixups) = fold_case_with_fixups(&tail_text);
        let old_text = std::mem::take(&mut self.text);
        let old_lower = std::mem::take(&mut self.lower);
        let old_fixups = self.fold_fixups.take();
        let old_fixups = old_fixups.as_deref().unwrap_or(&[]);
        let old_suffix_text_start = old_text.len() - old_after_text_len;
        let old_suffix_lower_start = old_lower.len() - old_after_lower_len;

        // Segment kinds, in new-row order.
        const KIND_PREFIX: u8 = 0;
        const KIND_MIDDLE: u8 = 1;
        const KIND_SUFFIX: u8 = 2;
        const KIND_TAIL: u8 = 3;
        struct Segment {
            text_start: usize,
            lower_start: usize,
            lower_len: usize,
            kind: u8,
        }
        let mut text = String::with_capacity(
            prefix_text_len + suffix_text_len + middle_text.len() + tail_text.len() + 4,
        );
        let mut lower = String::with_capacity(
            prefix_lower_len + suffix_lower_len + middle_lower.len() + tail_lower.len() + 4,
        );
        let mut segments: Vec<Segment> = Vec::with_capacity(4);
        {
            let mut append = |body: &str, folded: &str, kind: u8| {
                if !text.is_empty() && !body.is_empty() {
                    text.push(' ');
                    lower.push(' ');
                }
                let text_start = text.len();
                text.push_str(body);
                let lower_start = lower.len();
                lower.push_str(folded);
                segments.push(Segment {
                    text_start,
                    lower_start,
                    lower_len: folded.len(),
                    kind,
                });
            };
            append(
                &old_text[..prefix_text_len],
                &old_lower[..prefix_lower_len],
                KIND_PREFIX,
            );
            append(&middle_text, &middle_lower, KIND_MIDDLE);
            append(
                &old_text[old_suffix_text_start..old_suffix_text_start + suffix_text_len],
                &old_lower[old_suffix_lower_start..old_suffix_lower_start + suffix_lower_len],
                KIND_SUFFIX,
            );
            append(&tail_text, &tail_lower, KIND_TAIL);
        }

        // Fold fixups: copy the unchanged prefix/suffix steps (cheap: one
        // entry per length-changing char, usually none) and rebase only the
        // fresh middle/tail tables. The old code rebuilt a `Vec<u32>` with one
        // entry per folded byte here, copying the whole corpus per splice.
        let mut fixups: Vec<FoldFixup> = Vec::new();
        for segment in &segments {
            let base_delta = segment.text_start as i64 - segment.lower_start as i64;
            match segment.kind {
                KIND_PREFIX => copy_block_fixups(
                    &mut fixups,
                    old_fixups,
                    0,
                    0,
                    segment.lower_len,
                    segment.lower_start,
                    segment.text_start,
                ),
                KIND_SUFFIX => copy_block_fixups(
                    &mut fixups,
                    old_fixups,
                    old_suffix_lower_start,
                    old_suffix_text_start,
                    segment.lower_len,
                    segment.lower_start,
                    segment.text_start,
                ),
                _ => {
                    let fresh: &[FoldFixup] = if segment.kind == KIND_MIDDLE {
                        middle_fixups.as_deref().unwrap_or(&[])
                    } else {
                        tail_fixups.as_deref().unwrap_or(&[])
                    };
                    fixups.extend(fresh.iter().map(|fixup| FoldFixup {
                        folded_pos: fixup.folded_pos + segment.lower_start as u32,
                        delta: fixup.delta + base_delta,
                    }));
                }
            }
        }
        debug_assert_eq!(
            fixup_delta(&fixups, lower.len()),
            text.len() as i64 - lower.len() as i64
        );
        let new_fixups = if fixups.is_empty() {
            None
        } else {
            Some(fixups)
        };

        // Spans are cheap plain structs; regenerating them from the reused
        // row parses is far cheaper than re-folding text and keeps the
        // `row`/column bookkeeping exactly in sync with the new row list.
        let mut spans = Vec::with_capacity(
            prefix_rows.len() + new_middle.len() + suffix_rows.len() + new_tail.len(),
        );
        let mut cursor = 0usize;
        append_row_spans(&mut spans, &mut cursor, prefix_rows, 0);
        append_row_spans(&mut spans, &mut cursor, new_middle, prefix);
        append_row_spans(
            &mut spans,
            &mut cursor,
            suffix_rows,
            prefix + new_middle.len(),
        );
        append_row_spans(
            &mut spans,
            &mut cursor,
            new_tail,
            prefix + new_middle.len() + suffix_rows.len(),
        );
        debug_assert_eq!(cursor, text.len());

        self.text = text;
        self.lower = lower;
        self.fold_fixups = new_fixups;
        self.spans = spans;
        trace.log(
            "splice",
            &[
                ("prefix", prefix as u128),
                ("suffix", suffix_len as u128),
                ("suffix_start", suffix_start as u128),
                ("newmid", new_middle.len() as u128),
                ("tail", new_tail.len() as u128),
                ("oldlen", old_len as u128),
                ("text", self.text.len() as u128),
                ("lower", self.lower.len() as u128),
            ],
        );
    }
}

pub(crate) fn build_search_corpus(lines: &[String]) -> SearchCorpus {
    let rows: Vec<CachedSearchRow> = lines
        .iter()
        .map(|line| CachedSearchRow::parse(line))
        .collect();
    super::assemble_search_corpus(&rows)
}

pub(crate) fn find_tail_anchor(
    old_rows: &[CachedSearchRow],
    lines: &[String],
    prefix: usize,
    index: &RowContentIndex<'_>,
    counters: &AnchorCounters,
) -> Option<(usize, usize, usize)> {
    const MAX_TAIL_ROWS: usize = 32;
    const MIN_BLOCK_ROWS: usize = 256;
    let old_len = old_rows.len();
    let new_len = lines.len();
    if old_len < MIN_BLOCK_ROWS || new_len < MIN_BLOCK_ROWS {
        return None;
    }
    let mut candidates: Vec<usize> = Vec::with_capacity(MAX_TAIL_ROWS + 8);
    for offset in 0..=MAX_TAIL_ROWS {
        if let Some(position) = new_len.checked_sub(1 + offset) {
            if position > prefix {
                candidates.push(position);
            }
        }
    }
    for numerator in 1..8 {
        let position = new_len * numerator / 8;
        if position > prefix && position < new_len {
            candidates.push(position);
        }
    }
    candidates.sort_unstable();
    candidates.dedup();
    let candidates: Vec<usize> = candidates.into_iter().rev().collect();
    let mut tried_old: std::collections::HashSet<usize> = std::collections::HashSet::new();
    let mut best: Option<(usize, usize, usize)> = None;
    for new_end in candidates {
        let Some(old_hit) = index.unique(lines[new_end].as_str()) else {
            continue;
        };
        if old_hit < prefix || !tried_old.insert(old_hit) {
            continue;
        }
        counters.candidates.set(counters.candidates.get() + 1);
        let mut start_old = old_hit;
        let mut start_new = new_end;
        while start_old > prefix && start_new > prefix && {
            counters.compares.set(counters.compares.get() + 1);
            old_rows[start_old - 1].unchanged(&lines[start_new - 1])
        } {
            start_old -= 1;
            start_new -= 1;
        }
        let mut end_old = old_hit + 1;
        let mut end_new = new_end + 1;
        while end_old < old_len && end_new < new_len && {
            counters.compares.set(counters.compares.get() + 1);
            old_rows[end_old].unchanged(&lines[end_new])
        } {
            end_old += 1;
            end_new += 1;
        }
        let len = end_old - start_old;
        if len < MIN_BLOCK_ROWS {
            continue;
        }
        if best.is_none_or(|(_, _, best_len)| len > best_len) {
            best = Some((start_old, start_new, len));
            if len * 4 >= new_len * 3 {
                break;
            }
        }
    }
    best
}

/// Parse the rows of a new middle block, reusing the parse of any old row
/// whose RAW line content is identical. A windowed band slide re-renders
/// the same entries at a shifted row position; the prefix/suffix scan only
/// catches the aligned ends, while the bulk middle is identical content at
/// a different index (one wall-time tick line is enough to make suffix=0).
/// Content equality guarantees an identical parse (parse depends on the
/// line bytes only), so this is safe even across different rows. Returns
/// the rows and how many had to be parsed from scratch (PIR-TUI-011: the
/// re-parse was the dominant 150-280 ms of `sync_rows_incremental`).
pub(crate) fn parse_rows_reusing_old(
    old_rows: &[CachedSearchRow],
    lines: &[String],
    index: Option<&RowContentIndex<'_>>,
) -> (Vec<CachedSearchRow>, u64) {
    if old_rows.is_empty() {
        return (
            lines
                .iter()
                .map(|line| CachedSearchRow::parse(line))
                .collect(),
            lines.len() as u64,
        );
    }
    // Building the content index over a huge old band costs more than
    // parsing a handful of rows outright (the anchored splice usually
    // leaves only the new page/status rows in the middle block).
    if lines.len() < 64 {
        return (
            lines
                .iter()
                .map(|line| CachedSearchRow::parse(line))
                .collect(),
            lines.len() as u64,
        );
    }
    let mut parsed_count = 0u64;
    let rows = lines
        .iter()
        .map(
            |line| match index.and_then(|index| index.first(line.as_str())) {
                Some(index) => old_rows[index].clone(),
                None => {
                    parsed_count += 1;
                    CachedSearchRow::parse(line)
                }
            },
        )
        .collect();
    (rows, parsed_count)
}

#[cfg(test)]
mod fold_fixup_tests {
    use super::*;

    /// The pre-fix contract verbatim: one `u32` per folded byte, `None` only
    /// for an all-ASCII corpus (the implementation the sparse table replaces).
    fn legacy_fold_with_offsets(text: &str) -> (String, Option<Vec<u32>>) {
        if text.is_ascii() {
            return (text.to_ascii_lowercase(), None);
        }
        let mut folded = String::with_capacity(text.len());
        let mut offsets: Vec<u32> = Vec::with_capacity(text.len() + 1);
        for (index, c) in text.char_indices() {
            let mapped = fold_case_char(c);
            folded.push(mapped);
            for _ in 0..mapped.len_utf8() {
                offsets.push(index as u32);
            }
        }
        (folded, Some(offsets))
    }

    fn legacy_translate(offsets: &Option<Vec<u32>>, text_len: usize, pos: usize) -> usize {
        match offsets {
            None => pos,
            Some(offsets) => offsets
                .get(pos)
                .copied()
                .map(|offset| offset as usize)
                .unwrap_or(text_len),
        }
    }

    fn rows(lines: &[String]) -> Vec<CachedSearchRow> {
        lines
            .iter()
            .map(|line| CachedSearchRow::parse(line))
            .collect()
    }

    fn mixed_lines() -> Vec<String> {
        [
            "\x1b[38;5;244m─\x1b[0m ┌─────┬─────┐",
            "│ alpha │ Straße │",
            "└─────┴─────┘",
            "• bullet … ✓ done",
            "emoji 👩‍👩‍👧‍👦 and 🇯🇵 flag",
            "ẞtraße İstanbul Ⱥbc",
            "KELVIN \u{212a} LONG \u{017f}",
            "plain ascii tail",
        ]
        .iter()
        .map(|line| (*line).to_string())
        .collect()
    }

    /// The folded haystack must stay byte-identical to the per-byte map, and
    /// every character-boundary translation (the only positions a match can
    /// start or end on) must return exactly the old map's value.
    #[test]
    fn folding_and_translation_match_the_per_byte_map() {
        let lines = mixed_lines();
        let corpus = assemble_search_corpus(&rows(&lines));
        let (legacy_lower, legacy_offsets) = legacy_fold_with_offsets(&corpus.text);
        assert_eq!(corpus.lower, legacy_lower, "folded haystack changed");
        let entries = corpus
            .fold_fixups
            .as_ref()
            .expect("the ẞ/Ⱥ rows must produce fold fixups")
            .len();
        // One entry per LENGTH-CHANGING fold (ẞ, Ⱥ and the KELVIN SIGN), not
        // one per byte (the old map had one u32 per folded byte, ~4x the
        // corpus) nor per char.
        assert_eq!(entries, 3, "unexpected fold fixup count");
        assert!(corpus.text.len() > 80, "corpus too small to be meaningful");
        for pos in 0..=corpus.lower.len() {
            if !corpus.lower.is_char_boundary(pos) {
                continue;
            }
            assert_eq!(
                corpus.original_offset(pos),
                legacy_translate(&legacy_offsets, corpus.text.len(), pos),
                "facade-offset mismatch at folded byte {pos}"
            );
        }
        assert_eq!(
            corpus.original_offset(corpus.lower.len()),
            corpus.text.len(),
            "end of the folded haystack must map to the end of the original text"
        );
    }

    /// Box drawing, bullets, CJK and emoji all fold to a same-length char, so
    /// a non-ASCII transcript keeps the identity mapping (no table at all).
    #[test]
    fn a_non_ascii_corpus_without_length_changes_uses_the_identity_mapping() {
        let lines: Vec<String> = [
            "┌─────┬─────┐",
            "│ 日本語 │ 中文 │",
            "✓ • … — ✔",
            "👩‍👩‍👧‍👦 🚀 🇯🇵",
        ]
        .iter()
        .map(|line| (*line).to_string())
        .collect();
        let corpus = assemble_search_corpus(&rows(&lines));
        assert!(!corpus.text.is_ascii());
        assert_eq!(
            corpus.fold_fixups, None,
            "no length-changing folds expected"
        );
        for pos in 0..=corpus.lower.len() {
            assert_eq!(corpus.original_offset(pos), pos);
        }
    }

    /// A splice folds only the changed middle/tail rows; the unchanged prefix
    /// (hundreds of rows) must not be re-folded. The spliced corpus must stay
    /// byte-identical to a full rebuild, fixups included.
    #[test]
    fn a_splice_folds_only_the_changed_tail() {
        let old_lines: Vec<String> = (0..500)
            .map(|index| format!("row {index:03} ─ alpha beta ─ ✓ •"))
            .collect();
        let old_rows = rows(&old_lines);
        let mut corpus = assemble_search_corpus(&old_rows);
        assert!(corpus.text.len() > 10_000);

        let mut new_lines = old_lines.clone();
        new_lines[499] = "row 499 CHANGED ─ ẞ Ⱥ".to_string();
        new_lines.push("status 12:34:56 ─ tick".to_string());
        let new_rows = rows(&new_lines);

        let before = FOLDED_BYTES.with(std::cell::Cell::get);
        corpus.splice(
            &old_rows,
            499,
            499,
            0,
            &new_rows[499..500],
            &new_rows[500..],
        );
        let folded = FOLDED_BYTES.with(std::cell::Cell::get) - before;
        let (changed_bytes, _) = joined_block_lens(&new_rows[499..]);
        assert!(
            folded as usize <= changed_bytes + 1,
            "splice folded {folded} bytes for a {changed_bytes}-byte tail of a {}-byte corpus",
            corpus.text.len()
        );

        let rebuilt = assemble_search_corpus(&new_rows);
        assert_eq!(corpus.text, rebuilt.text);
        assert_eq!(corpus.lower, rebuilt.lower);
        assert_eq!(corpus.fold_fixups, rebuilt.fold_fixups);
        let entries = corpus.fold_fixups.as_ref().map_or(0, Vec::len);
        assert!(
            entries <= 2,
            "the splice kept {entries} fold fixups for two length-changing chars"
        );
        assert_eq!(corpus.spans.len(), rebuilt.spans.len());
        for (spliced, full) in corpus.spans.iter().zip(rebuilt.spans.iter()) {
            assert_eq!(
                (
                    spliced.text_start,
                    spliced.text_end,
                    spliced.row,
                    spliced.start_col,
                    spliced.end_col,
                    spliced.linear_columns,
                ),
                (
                    full.text_start,
                    full.text_end,
                    full.row,
                    full.start_col,
                    full.end_col,
                    full.linear_columns,
                )
            );
        }
    }

    /// A suffix block that contains a length-changing fold keeps its step in
    /// the spliced corpus (the step's position shifts with the block while the
    /// prefix and the fresh middle change the folded offsets around it).
    #[test]
    fn a_splice_keeps_suffix_fold_fixups_in_step() {
        let mut old_lines: Vec<String> = (0..300)
            .map(|index| format!("row {index:03} ─ alpha"))
            .collect();
        old_lines[5] = "prefix ẞ row".to_string();
        old_lines[260] = "suffix Ⱥ row".to_string();
        let old_rows = rows(&old_lines);
        let mut corpus = assemble_search_corpus(&old_rows);
        assert!(corpus.fold_fixups.is_some());

        let mut new_lines = old_lines.clone();
        for line in &mut new_lines[200..250] {
            *line = format!("{line} CHANGED");
        }
        new_lines.push("new tail ẞ".to_string());
        let new_rows = rows(&new_lines);

        corpus.splice(
            &old_rows,
            200,
            250,
            50,
            &new_rows[200..250],
            &new_rows[300..],
        );

        let rebuilt = assemble_search_corpus(&new_rows);
        assert_eq!(corpus.text, rebuilt.text);
        assert_eq!(corpus.lower, rebuilt.lower);
        assert_eq!(corpus.fold_fixups, rebuilt.fold_fixups);
        for pos in (0..=corpus.lower.len()).filter(|pos| corpus.lower.is_char_boundary(*pos)) {
            assert_eq!(corpus.original_offset(pos), rebuilt.original_offset(pos));
        }
    }
}
