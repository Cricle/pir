use super::*;

impl SearchFrameCache {
    /// Drop every cached row, corpus and match set (the overlay closing). The
    /// cumulative diagnostics counters survive.
    pub fn clear(&mut self) {
        self.query.clear();
        self.rows.clear();
        self.corpus = SearchCorpus::default();
        self.corpus_valid = false;
        self.matches_valid = false;
    }

    /// Rows re-parsed since construction (test seam: a one-row change must
    /// move this by exactly one).
    pub fn row_rebuilds(&self) -> u64 {
        self.row_rebuilds
    }

    /// Full corpus assemblies since construction.
    pub fn corpus_builds(&self) -> u64 {
        self.corpus_builds
    }

    /// Match scans since construction.
    pub fn match_runs(&self) -> u64 {
        self.match_runs
    }

    /// Content-index builds since construction (test seam for PIR-BIN-169).
    pub fn content_index_builds(&self) -> u64 {
        self.content_index_builds.get()
    }

    /// Anchor candidates extended after dedup/pruning (PIR-BIN-169).
    pub fn anchor_candidates_tried(&self) -> u64 {
        self.anchor_candidates_tried.get()
    }

    /// Row comparisons during anchor extension (PIR-BIN-169).
    pub fn anchor_compares(&self) -> u64 {
        self.anchor_compares.get()
    }

    /// Rows currently cached (0 after [`SearchFrameCache::clear`]).
    pub fn cached_rows(&self) -> usize {
        self.rows.len()
    }

    /// Whether the cached match set already answers `query`.
    pub fn is_current(&self, query: &str) -> bool {
        self.matches_valid && self.query == normalize_query(query)
    }

    /// Bring the cache up to date with `lines` / `query` when the caller does
    /// not know which rows changed. `Some(matches)` when the query or some row
    /// changed and the caller must publish the new match set; `None` when the
    /// cached set still applies.
    pub(crate) fn prepare(&mut self, lines: &[String], query: &str) -> Option<Vec<SearchMatch>> {
        self.prepare_rows(lines, query, RowChange::Unknown)
    }

    /// [`Self::prepare`] with the renderer's changed-row hint: `Some((first,
    /// last))` re-fingerprints only that inclusive range, `None` trusts that
    /// no row changed (a query edit or a length change still forces a full
    /// pass). The hint is what keeps a frame that only moved a dock row from
    /// hashing the whole transcript.
    pub(crate) fn prepare_with_hint(
        &mut self,
        lines: &[String],
        query: &str,
        changed: Option<(usize, usize)>,
    ) -> Option<Vec<SearchMatch>> {
        let change = match changed {
            Some((first, last)) => RowChange::Range(first, last),
            None => RowChange::None,
        };
        self.prepare_rows(lines, query, change)
    }

    fn prepare_rows(
        &mut self,
        lines: &[String],
        query: &str,
        change: RowChange,
    ) -> Option<Vec<SearchMatch>> {
        let normalized = normalize_query(query);
        if normalized != self.query {
            // A query edit only invalidates the MATCH set: the row parses and
            // the assembled corpus (spans + folded haystack) are
            // query-independent. Clearing them here re-stripped and re-folded
            // the whole materialized band on every keystroke, so typing into
            // a huge history fell behind the input queue (PIR-TUI-010).
            self.query = normalized.clone();
            self.matches_valid = false;
        }
        if normalized.is_empty() {
            if self.matches_valid {
                return None;
            }
            self.matches_valid = true;
            return Some(Vec::new());
        }
        let rows_changed = match change {
            RowChange::Unknown => self.sync_rows_incremental(lines),
            RowChange::None if self.rows.len() == lines.len() => false,
            RowChange::None => self.sync_rows_incremental(lines),
            RowChange::Range(first, last)
                if self.rows.len() == lines.len() && !lines.is_empty() =>
            {
                let changed = self.sync_rows_range(lines, first, last);
                if changed {
                    // The range path patches rows in place; its caller-owned
                    // corpus must be rebuilt below.
                    self.corpus_valid = false;
                }
                changed
            }
            RowChange::Range(..) => self.sync_rows_incremental(lines),
        };
        if rows_changed {
            self.matches_valid = false;
        }
        if !self.corpus_valid {
            let trace = crate::search_trace::Timer::new();
            self.corpus = super::assemble_search_corpus(&self.rows);
            self.corpus_valid = true;
            self.corpus_builds += 1;
            trace.log(
                "corpus_build",
                &[
                    ("rows", self.rows.len() as u128),
                    ("text", self.corpus.text.len() as u128),
                ],
            );
        }
        if self.matches_valid {
            return None;
        }
        self.matches_valid = true;
        self.match_runs += 1;
        let trace = crate::search_trace::Timer::new();
        let matches = super::find_corpus_matches(&self.corpus, &normalized);
        trace.log(
            "match_scan",
            &[
                ("rows", self.rows.len() as u128),
                ("lower", self.corpus.lower.len() as u128),
                ("matches", matches.len() as u128),
            ],
        );
        Some(matches)
    }

    /// Bring the row cache and corpus up to date with `lines`, reusing the
    /// parse of the longest common prefix AND suffix and splicing only the
    /// changed middle rows into the corpus (PIR-TUI-011). A windowed band
    /// slide usually drops old head rows or prepends a page, so the reused
    /// suffix/prefix keeps both the ANSI parse and the multi-MB case-fold
    /// off the per-keystroke path. Returns whether any row changed.
    fn sync_rows_incremental(&mut self, lines: &[String]) -> bool {
        let trace = crate::search_trace::Timer::new();
        let old_len = self.rows.len();
        let new_len = lines.len();
        if old_len == 0 {
            if new_len == 0 {
                trace.log("sync", &[("old", 0), ("new", 0), ("mode", 0)]);
                return false;
            }
            self.rows = lines
                .iter()
                .map(|line| CachedSearchRow::parse(line))
                .collect();
            self.row_rebuilds += new_len as u64;
            self.corpus = super::assemble_search_corpus(&self.rows);
            self.corpus_valid = true;
            self.corpus_builds += 1;
            trace.log(
                "sync",
                &[
                    ("old", old_len as u128),
                    ("new", new_len as u128),
                    ("mode", 1),
                    ("rebuilt", new_len as u128),
                ],
            );
            return true;
        }
        let common_max = old_len.min(new_len);
        let mut prefix = 0usize;
        while prefix < common_max && self.rows[prefix].unchanged(&lines[prefix]) {
            prefix += 1;
        }
        let mut suffix = 0usize;
        while suffix < common_max - prefix
            && self.rows[old_len - 1 - suffix].unchanged(&lines[new_len - 1 - suffix])
        {
            suffix += 1;
        }
        if prefix == old_len && prefix == new_len {
            trace.log(
                "sync",
                &[
                    ("old", old_len as u128),
                    ("new", new_len as u128),
                    ("mode", 0),
                    ("prefix", prefix as u128),
                    ("suffix", suffix as u128),
                ],
            );
            return false;
        }
        let mut suffix_start = old_len - suffix;
        let mut new_suffix_start = new_len - suffix;
        // PIR-BIN-169: build the content index ONCE for this sync and share it
        // between anchor discovery and all parse-reuse calls. The old code
        // rebuilt a full HashMap per call (3-4x per band slide).
        let index = if old_len >= 64 {
            self.content_index_builds
                .set(self.content_index_builds.get() + 1);
            Some(RowContentIndex::build(&self.rows))
        } else {
            None
        };
        let anchor_counters = AnchorCounters {
            candidates: std::cell::Cell::new(0),
            compares: std::cell::Cell::new(0),
        };
        if suffix < 4096 {
            // The aligned suffix scan stops at the first changed bottom
            // status row (wall-clock tick), even when the whole old band is
            // still present one row above it. Anchor on the last stable rows
            // and reuse that block instead (PIR-TUI-011).
            if let Some((anchor_old, anchor_new, anchor_len)) = index.as_ref().and_then(|idx| {
                super::find_tail_anchor(&self.rows, lines, prefix, idx, &anchor_counters)
            }) {
                // Only take the anchor when it replaces a large share of the
                // rows that would otherwise be re-parsed/re-folded; a small
                // block in a mostly-new frame just splits the splice and adds
                // the anchor scan on top (measured on the MID- walk page).
                let rows_to_process = new_len - prefix - anchor_len;
                let baseline_rows = new_len - prefix - suffix;
                if anchor_len > suffix && rows_to_process * 4 <= baseline_rows * 3 {
                    suffix_start = anchor_old;
                    new_suffix_start = anchor_new;
                    suffix = anchor_len;
                }
            }
        }
        self.anchor_candidates_tried
            .set(self.anchor_candidates_tried.get() + anchor_counters.candidates.get());
        self.anchor_compares
            .set(self.anchor_compares.get() + anchor_counters.compares.get());
        let old_middle = suffix_start - prefix;
        let new_middle = new_suffix_start - prefix;
        let new_tail = new_len - new_suffix_start - suffix;
        if prefix == 0 && suffix == 0 {
            // No reusable content: the band was genuinely rebuilt. Row parses
            // are still reused for lines whose raw content exists in the old
            // band (a shifted window).
            let (parsed, actual_parses) =
                super::parse_rows_reusing_old(&self.rows, lines, index.as_ref());
            self.rows = parsed;
            self.row_rebuilds += new_len as u64;
            self.corpus = super::assemble_search_corpus(&self.rows);
            self.corpus_valid = true;
            self.corpus_builds += 1;
            trace.log(
                "sync",
                &[
                    ("old", old_len as u128),
                    ("new", new_len as u128),
                    ("mode", 1),
                    ("rebuilt", new_len as u128),
                    ("parsed", actual_parses as u128),
                ],
            );
            return true;
        }
        let (parsed, middle_parses) = super::parse_rows_reusing_old(
            &self.rows,
            &lines[prefix..new_suffix_start],
            index.as_ref(),
        );
        let (tail_rows, tail_parses) = if new_tail == 0 {
            (Vec::new(), 0)
        } else {
            super::parse_rows_reusing_old(
                &self.rows,
                &lines[new_suffix_start + suffix..],
                index.as_ref(),
            )
        };
        self.row_rebuilds += (new_middle + new_tail) as u64;
        self.corpus.splice(
            &self.rows,
            prefix,
            suffix_start,
            suffix,
            &parsed,
            &tail_rows,
        );
        self.corpus_valid = true;
        self.corpus_builds += 1;
        // Move the reused blocks into the new row list (no deep clone of the
        // multi-MB run text).
        let mut old_rows = std::mem::take(&mut self.rows);
        let _old_tail = old_rows.split_off(suffix_start + suffix);
        let suffix_rows = old_rows.split_off(suffix_start);
        old_rows.truncate(prefix);
        let mut rows = Vec::with_capacity(new_len);
        rows.extend(old_rows);
        rows.extend(parsed);
        rows.extend(suffix_rows);
        rows.extend(tail_rows);
        self.rows = rows;
        debug_assert_eq!(self.rows.len(), new_len);
        trace.log(
            "sync",
            &[
                ("old", old_len as u128),
                ("new", new_len as u128),
                ("mode", 2),
                ("prefix", prefix as u128),
                ("suffix", suffix as u128),
                ("suffix_start", suffix_start as u128),
                ("oldmid", old_middle as u128),
                ("newmid", new_middle as u128),
                ("tail", new_tail as u128),
                ("rebuilt", (new_middle + new_tail) as u128),
                ("parsed", (middle_parses + tail_parses) as u128),
            ],
        );
        true
    }

    /// Re-fingerprint only the inclusive `[first, last]` row range (clamped to
    /// the frame). Lengths are equal (checked by the caller), so unchanged
    /// rows outside the range keep their cached parse.
    fn sync_rows_range(&mut self, lines: &[String], first: usize, last: usize) -> bool {
        let last = last.min(lines.len() - 1);
        let first = first.min(last);
        let mut changed = false;
        for (index, line) in lines.iter().enumerate().take(last + 1).skip(first) {
            if self.rows[index].unchanged(line) {
                continue;
            }
            self.rows[index] = CachedSearchRow::parse(line);
            self.row_rebuilds += 1;
            changed = true;
        }
        changed
    }
}

/// Collapse whitespace runs and trim (upstream `normalizeQuery`).
pub fn normalize_query(query: &str) -> String {
    query.split_whitespace().collect::<Vec<_>>().join(" ")
}
