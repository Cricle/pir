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

/// Case-fold `text` and, for non-ASCII input, build the folded-byte →
/// original-byte map used to translate matches back (see
/// [`SearchCorpus::fold_offsets`]).
fn fold_case_with_offsets(text: &str) -> (String, Option<Vec<u32>>) {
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
    let (folded, offsets) = fold_case_with_offsets(&corpus.text);
    corpus.lower = folded;
    corpus.fold_offsets = offsets;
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

impl SearchCorpus {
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
        let (middle_lower, middle_offsets) = fold_case_with_offsets(&middle_text);
        let (tail_lower, tail_offsets) = fold_case_with_offsets(&tail_text);
        let old_text = std::mem::take(&mut self.text);
        let old_lower = std::mem::take(&mut self.lower);
        let old_offsets = self.fold_offsets.take();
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

        // Fold offsets: reuse the prefix/suffix slices and build only the new
        // middle/tail mappings. `None` keeps the all-ASCII identity mapping.
        let new_offsets =
            if old_offsets.is_some() || middle_offsets.is_some() || tail_offsets.is_some() {
                let mut offsets: Vec<u32> = Vec::with_capacity(lower.len());
                for segment in &segments {
                    if segment.lower_start > offsets.len() {
                        // Single-space separator immediately before this block.
                        offsets.push((segment.text_start - 1) as u32);
                    }
                    match segment.kind {
                        KIND_PREFIX => match &old_offsets {
                            Some(source) => {
                                offsets.extend_from_slice(&source[..segment.lower_len]);
                            }
                            None => offsets.extend(
                                (0..segment.lower_len as u32)
                                    .map(|index| segment.text_start as u32 + index),
                            ),
                        },
                        KIND_SUFFIX => match &old_offsets {
                            Some(source) => {
                                let delta =
                                    segment.text_start as i64 - old_suffix_text_start as i64;
                                offsets.extend(
                                    source[old_suffix_lower_start
                                        ..old_suffix_lower_start + segment.lower_len]
                                        .iter()
                                        .map(|offset| (i64::from(*offset) + delta) as u32),
                                );
                            }
                            None => offsets.extend(
                                (0..segment.lower_len as u32)
                                    .map(|index| segment.text_start as u32 + index),
                            ),
                        },
                        _ => {
                            let fresh = if segment.kind == KIND_MIDDLE {
                                &middle_offsets
                            } else {
                                &tail_offsets
                            };
                            match fresh {
                                Some(source) => offsets.extend(
                                    source
                                        .iter()
                                        .map(|offset| segment.text_start as u32 + *offset),
                                ),
                                None => offsets.extend(
                                    (0..segment.lower_len as u32)
                                        .map(|index| segment.text_start as u32 + index),
                                ),
                            }
                        }
                    }
                }
                debug_assert_eq!(offsets.len(), lower.len());
                Some(offsets)
            } else {
                None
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
        self.fold_offsets = new_offsets;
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
