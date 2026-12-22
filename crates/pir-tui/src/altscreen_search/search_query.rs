use super::*;

/// Case-insensitive literal search over the corpus (upstream builds a
/// `giu` regex from the escaped query; pir implements the same
/// canonicalization — per-code-point Unicode case folding on both sides —
/// with a byte-substring scan, so non-ASCII letters match regardless of case
/// while `ß`/`SS` style full foldings do not, exactly like the `iu` regex).
pub(crate) fn find_corpus_matches(corpus: &SearchCorpus, normalized: &str) -> Vec<SearchMatch> {
    if normalized.is_empty() {
        return Vec::new();
    }
    let haystack = &corpus.lower;
    let needle = super::fold_case(normalized);
    let needle_bytes = needle.as_bytes();
    let mut matches = Vec::new();
    if needle_bytes.is_empty() {
        return matches;
    }
    let haystack_bytes = haystack.as_bytes();
    let mut span_index = 0usize;
    let mut search_from = 0usize;
    loop {
        if search_from >= haystack.len() {
            break;
        }
        // Byte slicing panics on a non-char-boundary index; advance to the
        // next boundary (UTF-8 is self-synchronizing, so a needle match can
        // only start at a boundary — this guards the +1 resume step).
        while search_from < haystack.len() && !haystack.is_char_boundary(search_from) {
            search_from += 1;
        }
        if search_from >= haystack.len() {
            break;
        }
        let Some(relative) = find_substring(&haystack_bytes[search_from..], needle_bytes) else {
            break;
        };
        let folded_start = search_from + relative;
        let folded_end = folded_start + needle.len();
        // Resume one char after the match start.
        search_from = (folded_start + 1).min(haystack.len()).max(search_from + 1);
        // Translate the folded byte range back to the ORIGINAL corpus text:
        // spans and segments index `corpus.text` bytes.
        let (start, end) = match &corpus.fold_offsets {
            None => (folded_start, folded_end),
            Some(offsets) => {
                let original_start = offsets.get(folded_start).copied().unwrap_or(0) as usize;
                let original_end = offsets
                    .get(folded_end)
                    .copied()
                    .map(|offset| offset as usize)
                    .unwrap_or(corpus.text.len());
                (original_start, original_end)
            }
        };
        // Advance to the first span that can overlap the match.
        while span_index < corpus.spans.len() && corpus.spans[span_index].text_end <= start {
            span_index += 1;
        }
        let mut segments: Vec<SearchSegment> = Vec::new();
        for span in &corpus.spans[span_index.min(corpus.spans.len())..] {
            if span.text_start >= end {
                break;
            }
            if span.text_end <= start {
                continue;
            }
            let (start_col, end_col) = if span.linear_columns {
                (
                    span.start_col + start.saturating_sub(span.text_start),
                    span.start_col + end.min(span.text_end) - span.text_start,
                )
            } else {
                (span.start_col, span.end_col)
            };
            match segments.last_mut() {
                Some(previous) if previous.row == span.row && start_col <= previous.end_col => {
                    previous.end_col = previous.end_col.max(end_col);
                }
                _ => segments.push(SearchSegment {
                    row: span.row,
                    start_col,
                    end_col,
                }),
            }
        }
        while span_index < corpus.spans.len() && corpus.spans[span_index].text_end <= end {
            span_index += 1;
        }
        if !segments.is_empty() {
            matches.push(SearchMatch { segments });
            if matches.len() >= SEARCH_MATCH_LIMIT {
                // The count text and the navigation both stop here; a capped
                // set is a bounded, truthful prefix of the full match list.
                break;
            }
        }
    }
    matches
}

/// Plain byte-substring search over the folded corpus.
///
/// Uses `memchr::memmem`'s SIMD-accelerated finder: a one-character query
/// over a multi-MB band re-scanned on every keystroke is the hot path of the
/// transcript search, and `windows()` compared one candidate per byte.
/// `memmem::find` returns the first occurrence; the caller resumes one char
/// past the match start, so overlapping occurrences are still visited.
fn find_substring(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    if needle.is_empty() || haystack.len() < needle.len() {
        return None;
    }
    memchr::memmem::find(haystack, needle)
}

/// Search the rendered frame lines (upstream `findAltScreenSearchMatches`).
pub fn find_search_matches(lines: &[String], query: &str) -> Vec<SearchMatch> {
    let normalized = normalize_query(query);
    if normalized.is_empty() {
        return Vec::new();
    }
    super::find_corpus_matches(&super::build_search_corpus(lines), &normalized)
}

// ---------------------------------------------------------------------------
// ANSI column splicing (match / selection paint)
// ---------------------------------------------------------------------------

/// Wrap visible-cell columns `[start, end)` of an ANSI line with `open` /
/// `close` sequences, preserving the surrounding SGR state (upstream
/// `applySearchTextHighlight` re-opens the active codes after a highlight
/// closes). Ranges must be sorted and non-overlapping. Column boundaries are
/// grapheme clusters — a ZWJ emoji, flag pair or wide CJK cell is painted
/// whole, never split mid-cluster.
pub fn splice_columns(line: &str, ranges: &[(usize, usize, &'static str, &'static str)]) -> String {
    if ranges.is_empty() {
        return line.to_string();
    }
    let mut out = String::with_capacity(line.len() + ranges.len() * 12);
    let mut col = 0usize;
    let mut next_range = 0usize;
    // The range currently painted: `(end_col, close_seq)`.
    let mut open: Option<(usize, &'static str)> = None;
    let mut active_codes: Vec<String> = Vec::new();
    let mut chars = line.chars().peekable();
    while let Some(c) = chars.next() {
        if c == '\x1b' {
            // Copy the escape sequence verbatim; remember SGR codes so the
            // style can be restored after a highlight closes.
            let mut seq = String::from("\x1b");
            if chars.peek() == Some(&'[') {
                seq.push(chars.next().unwrap_or('\x1b'));
                for ch in chars.by_ref() {
                    seq.push(ch);
                    if ('@'..='~').contains(&ch) {
                        break;
                    }
                }
                if seq.ends_with('m') && seq.len() > 2 {
                    active_codes.push(seq.clone());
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
            out.push_str(&seq);
            continue;
        }
        // The plain run up to the next escape sequence: escape sequences are
        // never part of a grapheme cluster, so each run segments on its own.
        let mut run = String::new();
        run.push(c);
        while let Some(&next) = chars.peek() {
            if next == '\x1b' {
                break;
            }
            run.push(next);
            chars.next();
        }
        // Iterate the clusters directly instead of materializing
        // `ansi::grapheme_clusters`' `Vec<&str>`: the run is consumed once,
        // left to right (the decoration path hits this for every painted row).
        for cluster in UnicodeSegmentation::graphemes(run.as_str(), true) {
            // Close the painted range when this cluster starts at or past
            // its end.
            if let Some((end, close)) = open {
                if col >= end {
                    out.push_str(close);
                    for code in &active_codes {
                        out.push_str(code);
                    }
                    open = None;
                }
            }
            // Open the next range when it starts at or before this cluster.
            // A range entirely left of the line (zero-width start) is
            // skipped.
            while next_range < ranges.len() && ranges[next_range].0 <= col {
                let (_, end, open_seq, close_seq) = ranges[next_range];
                next_range += 1;
                if end > col && open.is_none() {
                    out.push_str(open_seq);
                    open = Some((end, close_seq));
                }
            }
            out.push_str(cluster);
            let width = if cluster == "\t" {
                3
            } else {
                ansi::grapheme_width(cluster)
            };
            // L13: no `.max(1)` clamp. `ansi::visible_width` (the frame's layout
            // truth, and `osc8_link_at_column`'s walk) gives a zero-width
            // cluster 0 cells; clamping here shifted every later column by
            // one, so a match/selection painted one cell to the right of the
            // cell the same line reported for clicks.
            col += width;
        }
    }
    // A range extending past the line end stays painted to the end.
    if let Some((_, close)) = open {
        out.push_str(close);
        for code in &active_codes {
            out.push_str(code);
        }
    }
    out
}

/// Slice visible columns `[start, end)` of a PLAIN text line (already
/// ANSI-stripped) into a new string — port of upstream `sliceByColumn(line,
/// start, end - start, true)` (`utils.ts:1263-1265` over `sliceWithWidth`):
/// columns are measured over grapheme clusters, and a cluster is kept only
/// when it lies fully inside the range, so a ZWJ emoji, a flag pair or a
/// wide CJK cell is never cut in half.
pub fn slice_columns(plain: &str, start: usize, end: usize) -> String {
    if end <= start {
        return String::new();
    }
    let mut out = String::new();
    let mut col = 0usize;
    // Same lazy iteration as `splice_columns`: clusters are consumed in order
    // with an early stop, so the intermediate vec bought nothing.
    for cluster in UnicodeSegmentation::graphemes(plain, true) {
        if col >= end {
            break;
        }
        let width = if cluster == "\t" {
            3
        } else {
            ansi::grapheme_width(cluster)
        };
        if col >= start && col + width <= end {
            out.push_str(cluster);
        }
        col += width;
    }
    out
}

// ---------------------------------------------------------------------------
// Interaction state
// ---------------------------------------------------------------------------

impl Default for AltScreenConfig {
    fn default() -> Self {
        // Upstream SETTINGS_DEFAULTS: fullscreenScrollbar "auto",
        // fullscreenCopyOnSelect true.
        Self {
            scrollbar: ScrollbarMode::Auto,
            copy_on_select: true,
        }
    }
}

impl LiveAltScreenConfig {
    pub fn new(config: AltScreenConfig) -> Self {
        Self {
            config: std::sync::Mutex::new(config),
        }
    }

    /// The current resolved values (cheap lock + copy).
    pub fn snapshot(&self) -> AltScreenConfig {
        *self
            .config
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    /// Apply `fullscreenScrollbar` live (upstream `onFullscreenScrollbarChange`).
    pub fn set_scrollbar(&self, scrollbar: ScrollbarMode) {
        self.config
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .scrollbar = scrollbar;
    }

    /// Apply `fullscreenCopyOnSelect` live (upstream
    /// `onFullscreenCopyOnSelectChange`).
    pub fn set_copy_on_select(&self, enabled: bool) {
        self.config
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .copy_on_select = enabled;
    }
}

/// Whether the transcript must reserve its last column for the scrollbar
/// (`fullscreen && fullscreenScrollbar == "always"`). Re-evaluated by the
/// runtime mode switch and by a live `fullscreenScrollbar` change.
pub fn transcript_reserves_scrollbar(fullscreen: bool, config: &AltScreenConfig) -> bool {
    fullscreen && config.scrollbar == ScrollbarMode::Always
}
