use super::*;

// ---------------------------------------------------------------------------
// Default DB path
// ---------------------------------------------------------------------------

/// Stable FNV-1a 64-bit hash of the canonical project path (hex, 16 chars).
/// Version-independent on purpose: a Rust `DefaultHasher` is not stable across
/// toolchains, and the DB file name must survive upgrades.
pub fn project_hash(path: &Path) -> String {
    let mut text = path.to_string_lossy().into_owned();
    // Windows paths are case-insensitive; normalize so the same project
    // reached through differently-cased paths shares one database.
    if cfg!(windows) {
        text.make_ascii_lowercase();
    }
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for byte in text.as_bytes() {
        hash ^= u64::from(*byte);
        hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
    }
    format!("{hash:016x}")
}

/// `<base>/context-mode/<hash-of-cwd>.db`. Both inputs are already resolved
/// (session cwd or process cwd; the agent dir or the hermetic override) and
/// the cwd is canonicalized, so differently-spelled paths to the same
/// directory hash identically.
pub(super) fn default_db_path(cwd: &Path, base: &Path) -> PathBuf {
    base.join("context-mode")
        .join(format!("{}.db", project_hash(cwd)))
}

// ---------------------------------------------------------------------------
// Snippets
// ---------------------------------------------------------------------------

/// A ~`max_chars` window around the first matching query term (or the head of
/// the section when nothing matches).
pub(super) fn make_snippet(content: &str, terms: &[String], max_chars: usize) -> String {
    let window = max_chars.max(80);
    // A byte length at or below the window bounds the char count too: the
    // whole section fits, so skip the char scan entirely (the common case for
    // ~2 KiB chunks).
    if content.len() <= window {
        return content.trim().to_owned();
    }
    let chars_len = content.chars().count();
    if chars_len == 0 {
        return String::new();
    }
    // The whole section fits: no lowercase scan and no second allocation
    // beyond the trimmed result.
    if chars_len <= window {
        return content.trim().to_owned();
    }
    let mut position = None;
    if !terms.is_empty() {
        // ASCII is the common case for code/log chunks; `to_ascii_lowercase`
        // avoids the Unicode case-fold machinery without changing the match
        // semantics for non-ASCII input (that still uses `to_lowercase`).
        let lowered = if content.is_ascii() {
            content.to_ascii_lowercase()
        } else {
            content.to_lowercase()
        };
        for term in terms {
            let needle = term.to_lowercase();
            if needle.is_empty() {
                continue;
            }
            if let Some(byte_index) = lowered.find(&needle) {
                // Lowercasing can change byte lengths (e.g. 'İ'), so the match
                // offset is only reusable when it is still a char boundary.
                position = Some(if content.is_char_boundary(byte_index) {
                    content[..byte_index].chars().count()
                } else {
                    0
                });
                break;
            }
        }
    }
    let center = position.unwrap_or(0);
    let start = center.saturating_sub(window / 3);
    let end = (start + window).min(chars_len);
    let start = end.saturating_sub(window);
    if start == 0 && end == chars_len {
        return content.trim().to_owned();
    }
    // Convert the two char indices to byte offsets in one pass instead of
    // collecting the whole section into a `Vec<char>` (4 bytes per char).
    let mut start_byte = content.len();
    let mut end_byte = content.len();
    for (char_index, (byte_index, _)) in content.char_indices().enumerate() {
        if char_index == start {
            start_byte = byte_index;
        }
        if char_index == end {
            end_byte = byte_index;
            break;
        }
    }
    let mut snippet = content[start_byte..end_byte].trim().to_owned();
    if start > 0 {
        snippet.insert(0, '…');
    }
    if end < chars_len {
        snippet.push('…');
    }
    snippet
}

/// FTS5 MATCH expression from a natural-language query: alphanumeric terms
/// OR-ed, each quoted (so FTS operators in user input cannot make the query
/// fail). `None` when the query has no indexable terms.
///
/// The second return value reports whether any term contains non-ASCII
/// characters (CJK and friends). The `unicode61` tokenizer folds every run of
/// contiguous CJK characters into a single FTS token (`令牌轮换会记录审计事件`
/// is one token), so a shorter CJK query never matches it; the caller uses the
/// flag to run a LIKE fallback scan when FTS returns no rows.
pub(super) fn build_match_expression(query: &str) -> Option<(String, Vec<String>, bool)> {
    let mut terms = Vec::new();
    let mut non_ascii = false;
    let mut current = String::new();
    for ch in query.chars() {
        if ch.is_alphanumeric() || ch == '_' {
            if !ch.is_ascii() {
                non_ascii = true;
            }
            current.push(ch);
        } else if !current.is_empty() {
            terms.push(std::mem::take(&mut current));
        }
    }
    if !current.is_empty() {
        terms.push(current);
    }
    if terms.is_empty() {
        return None;
    }
    let expression = terms
        .iter()
        .map(|term| format!("\"{}\"", term.replace('"', "")))
        .collect::<Vec<_>>()
        .join(" OR ");
    Some((expression, terms, non_ascii))
}

/// LIKE fallback for queries the FTS tokenizer cannot match — specifically CJK
/// runs, which `unicode61` collapses into one token per contiguous run. A
/// substring scan over `chunks.content` (and `title`) is the only tokenizer-
/// independent way to serve them, and it works on existing databases with no
/// schema change or reindex. Ranked like FTS: title matches weigh five times a
/// content match, then by hit count; deterministic tiebreak on id. Bounded by
/// the same filters/limit as [`SEARCH_SQL`].
pub(super) fn like_fallback_search(
    connection: &Connection,
    terms: &[String],
    source: Option<&str>,
    content_type: Option<&str>,
    limit: i64,
) -> rusqlite::Result<Vec<SearchHit>> {
    // Escape LIKE wildcards so a query containing % or _ keeps its literal
    // meaning. The escaped pattern is paired with `ESCAPE '\'` per LIKE so
    // backslash, percent and underscore all stay literal.
    let likes = terms
        .iter()
        .map(|term| {
            format!(
                "%{}%",
                term.replace('\\', "\\\\")
                    .replace('%', "\\%")
                    .replace('_', "\\_")
            )
        })
        .collect::<Vec<_>>();
    let conditions = terms
        .iter()
        .map(|_| "(c.title LIKE ? ESCAPE '\\' OR c.content LIKE ? ESCAPE '\\')".to_string())
        .collect::<Vec<_>>()
        .join(" OR ");
    let source_index = likes.len() * 2 + 1;
    let type_index = source_index + 1;
    let sql = format!(
        "SELECT c.id, c.title, c.source, c.content_type, c.line_start, c.line_end, c.content, \
                c.indexed_at \
         FROM chunks c \
         WHERE ({conditions}) \
           AND (?{source_index} IS NULL OR c.source = ?{source_index}) \
           AND (?{type_index} IS NULL OR LOWER(c.content_type) = ?{type_index}) \
         LIMIT 200"
    );
    let mut statement = connection.prepare_cached(&sql)?;
    let mut bindings: Vec<rusqlite::types::Value> = Vec::with_capacity(likes.len() * 2 + 2);
    for like in &likes {
        bindings.push(like.clone().into());
        bindings.push(like.clone().into());
    }
    bindings.push(source.map(str::to_owned).into());
    bindings.push(content_type.map(str::to_owned).into());
    let mut rows = statement.query(rusqlite::params_from_iter(bindings.iter()))?;
    let mut scored: Vec<(f64, i64, SearchHit)> = Vec::new();
    while let Some(row) = rows.next()? {
        let id: i64 = row.get(0)?;
        let title: String = row.get(1)?;
        let content: String = row.get(6)?;
        let mut score = 0.0;
        for term in terms {
            let title_hits = count_occurrences(&title, term);
            let content_hits = count_occurrences(&content, term);
            // Mirror `bm25(fts, 5.0, 1.0)`: a title hit is worth five
            // content hits. Fractional weight per occurrence keeps multiple
            // occurrences ranked above single ones without exploding scores.
            score += 5.0 * title_hits as f64 + content_hits as f64;
        }
        let hit = SearchHit {
            id,
            title: row.get(1)?,
            source: row.get(2)?,
            content_type: row.get(3)?,
            // Reuse the full content for snippet computation below.
            snippet: String::new(),
            line_start: row.get(4)?,
            line_end: row.get(5)?,
            indexed_at: row.get(7)?,
            score: 0.0,
        };
        scored.push((score, id, hit));
    }
    scored.sort_by(|a, b| b.0.total_cmp(&a.0).then_with(|| a.1.cmp(&b.1)));
    Ok(scored
        .into_iter()
        .take(limit.max(0) as usize)
        .map(|(score, _, mut hit)| {
            hit.score = score;
            hit
        })
        .collect())
}

/// Case-sensitive occurrence count; CJK terms have no case folding, and the
/// LIKE comparison above is case-sensitive for them by SQLite's default
/// (non-ASCII LIKE is case-sensitive), so both sides agree.
pub(super) fn count_occurrences(haystack: &str, needle: &str) -> usize {
    if needle.is_empty() {
        return 0;
    }
    let mut count = 0usize;
    let mut rest = haystack;
    while let Some(position) = rest.find(needle) {
        count += 1;
        rest = &rest[position + needle.len()..];
    }
    count
}

/// Fill `snippet` for LIKE-fallback hits with the same [`make_snippet`]
/// window the FTS path uses, centered on the first matching term.
pub(super) fn fill_snippet(hit: &mut SearchHit, content: &str, terms: &[String]) {
    hit.snippet = make_snippet(content, terms, SNIPPET_CHARS);
}
