use super::*;

fn renderable_edit_pairs(args: &serde_json::Value) -> Option<Vec<(String, String)>> {
    // Upstream requires a truthy `path` (preferring `path` over `file_path`).
    let has_path = matches!(super::str_arg(args, "path"), ArgStr::Str(value) if !value.is_empty())
        || matches!(super::str_arg(args, "file_path"), ArgStr::Str(value) if !value.is_empty());
    if !has_path {
        return None;
    }
    if let Some(edits) = args.get("edits").and_then(serde_json::Value::as_array) {
        if !edits.is_empty() {
            let pairs: Option<Vec<(String, String)>> = edits
                .iter()
                .map(|edit| {
                    let old = edit.get("oldText")?.as_str()?;
                    let new = edit.get("newText")?.as_str()?;
                    Some((old.to_string(), new.to_string()))
                })
                .collect();
            if let Some(pairs) = pairs {
                return Some(pairs);
            }
        }
    }
    match (
        args.get("oldText").and_then(serde_json::Value::as_str),
        args.get("newText").and_then(serde_json::Value::as_str),
    ) {
        (Some(old), Some(new)) => Some(vec![(old.to_string(), new.to_string())]),
        _ => None,
    }
}

/// Word-level inverse highlighting (`renderIntraLineDiff`, components/diff.ts:26-66):
/// a whitespace/non-whitespace token LCS approximating `Diff.diffWords`;
/// changed runs render inverse-video (chalk `inverse` = SGR 7/27), with the
/// leading whitespace of the first changed run left plain.
///
/// Above [`INTRA_LINE_DIFF_MAX_CELLS`] / [`INTRA_LINE_DIFF_MAX_TOKENS`] the
/// pair falls back to the plain whole-line rendering (the same shape the
/// multi-line branch emits): no LCS and no inverse runs, just the replaced
/// text for each side. Small/medium inputs keep the exact previous output.
fn render_intra_line_diff(old_content: &str, new_content: &str) -> (String, String) {
    fn token_count(text: &str) -> usize {
        let mut count = 0usize;
        let mut current_ws: Option<bool> = None;
        for ch in text.chars() {
            let ws = ch.is_whitespace();
            match current_ws {
                Some(flag) if flag == ws => {}
                Some(_) => {
                    count += 1;
                    current_ws = Some(ws);
                }
                None => current_ws = Some(ws),
            }
        }
        if current_ws.is_some() {
            count += 1;
        }
        count
    }
    /// Token spans borrow the (tab-expanded) input; unlike the old
    /// `Vec<String>` this costs one allocation and no per-token copies.
    fn tokens(text: &str, count: usize) -> Vec<&str> {
        let mut out: Vec<&str> = Vec::with_capacity(count);
        let mut start = 0usize;
        let mut current_ws: Option<bool> = None;
        for (idx, ch) in text.char_indices() {
            let ws = ch.is_whitespace();
            match current_ws {
                Some(flag) if flag == ws => {}
                Some(_) => {
                    out.push(&text[start..idx]);
                    start = idx;
                    current_ws = Some(ws);
                }
                None => current_ws = Some(ws),
            }
        }
        if current_ws.is_some() {
            out.push(&text[start..]);
        }
        out
    }
    fn push_inverse(line: &mut String, value: &str) {
        line.push_str("\u{1b}[7m");
        line.push_str(value);
        line.push_str("\u{1b}[27m");
    }
    fn push_changed(line: &mut String, value: &str, first: &mut bool) {
        if *first {
            let lead_len = value.len() - value.trim_start().len();
            line.push_str(&value[..lead_len]);
            let rest = &value[lead_len..];
            if !rest.is_empty() {
                push_inverse(line, rest);
            }
            *first = false;
        } else if !value.is_empty() {
            push_inverse(line, value);
        }
    }

    let old_content = super::replace_tabs_cow(old_content);
    let new_content = super::replace_tabs_cow(new_content);
    if old_content == new_content {
        return (old_content.into_owned(), new_content.into_owned());
    }
    // Upstream #9274: pull the shared leading whitespace out before diffing,
    // so a leading insertion cannot swallow the indentation into the added
    // segment and drop it from the removed line.
    let common_indent_len: usize = old_content
        .chars()
        .zip(new_content.chars())
        .take_while(|(old, new)| old == new && old.is_whitespace())
        .map(|(ch, _)| ch.len_utf8())
        .sum();
    let old_body = &old_content[common_indent_len..];
    let new_body = &new_content[common_indent_len..];
    let n = token_count(old_body);
    let m = token_count(new_body);
    if n.saturating_mul(m) > INTRA_LINE_DIFF_MAX_CELLS
        || n.saturating_add(m) > INTRA_LINE_DIFF_MAX_TOKENS
    {
        return (old_content.into_owned(), new_content.into_owned());
    }
    let old_tokens = tokens(old_body, n);
    let new_tokens = tokens(new_body, m);
    // One flat `u32` table instead of `n + 1` `usize` rows: an LCS length is
    // bounded by `min(n, m) <= INTRA_LINE_DIFF_MAX_TOKENS` and the cell budget
    // above keeps this allocation at ~1.3 MB.
    let width = m + 1;
    let mut dp = vec![0u32; (n + 1) * width];
    for i in (0..n).rev() {
        let row = i * width;
        let next_row = row + width;
        for j in (0..m).rev() {
            dp[row + j] = if old_tokens[i] == new_tokens[j] {
                dp[next_row + j + 1] + 1
            } else {
                dp[next_row + j].max(dp[row + j + 1])
            };
        }
    }
    let common_indent = &old_content[..common_indent_len];
    let mut removed_line = common_indent.to_string();
    let mut added_line = removed_line.clone();
    let mut first_removed = true;
    let mut first_added = true;
    let (mut i, mut j) = (0usize, 0usize);
    while i < n || j < m {
        if i < n && j < m && old_tokens[i] == new_tokens[j] {
            removed_line.push_str(old_tokens[i]);
            added_line.push_str(old_tokens[i]);
            i += 1;
            j += 1;
        } else if j >= m || (i < n && dp[(i + 1) * width + j] >= dp[i * width + j + 1]) {
            push_changed(&mut removed_line, old_tokens[i], &mut first_removed);
            i += 1;
        } else {
            push_changed(&mut added_line, new_tokens[j], &mut first_added);
            j += 1;
        }
    }
    (removed_line, added_line)
}

/// `formatEditResult` (renderers/edit.ts:87-114) + `renderDiff`
/// (components/diff.ts:79-147): errors render the raw error text; success
/// renders a DIFF view of the change in `toolDiffRemoved`/`toolDiffAdded`.
/// Upstream's diff comes from `details.diff` (a file-accurate, line-numbered
/// diff); the TUI entry carries no `details`, so the diff view is rebuilt
/// from the call's own `edits[]`: removed block (`-`), then added block
/// (`+`), with intra-line inverse on single-line replacements
/// (diff.ts:113-134). Line-number columns and context lines are omitted
/// (gap); a large `edits[]` may therefore show more text than upstream's
/// context-clamped diff.
pub(crate) fn edit_result_body(
    args: &serde_json::Value,
    output: &str,
    is_error: bool,
) -> Option<String> {
    if is_error {
        if output.is_empty() {
            return None;
        }
        return Some(format!(
            "\n{}",
            with_theme(|theme| theme.fg(ThemeColor::Error, output))
        ));
    }
    let edits = renderable_edit_pairs(args)?;
    let mut lines: Vec<String> = Vec::new();
    for (old_text, new_text) in edits {
        let old_lines: Vec<&str> = old_text.split('\n').collect();
        let new_lines: Vec<&str> = new_text.split('\n').collect();
        // diff.ts:115-134: intra-line diffing only for exactly one removed +
        // one added line; otherwise all removed lines first, then all added.
        if old_lines.len() == 1 && new_lines.len() == 1 {
            let (removed, added) = render_intra_line_diff(old_lines[0], new_lines[0]);
            lines.push(with_theme(|theme| {
                theme.fg(ThemeColor::ToolDiffRemoved, &format!("-{removed}"))
            }));
            lines.push(with_theme(|theme| {
                theme.fg(ThemeColor::ToolDiffAdded, &format!("+{added}"))
            }));
        } else {
            for line in &old_lines {
                lines.push(with_theme(|theme| {
                    theme.fg(
                        ThemeColor::ToolDiffRemoved,
                        &format!("-{}", super::replace_tabs_cow(line)),
                    )
                }));
            }
            for line in &new_lines {
                lines.push(with_theme(|theme| {
                    theme.fg(
                        ThemeColor::ToolDiffAdded,
                        &format!("+{}", super::replace_tabs_cow(line)),
                    )
                }));
            }
        }
    }
    if lines.is_empty() {
        return None;
    }
    Some(format!("\n{}", lines.join("\n")))
}

// --- Diff rendering (components/diff.ts) -----------------------------------

/// `parseDiffLine` (components/diff.ts:6-13), regex `^([+-\s])(\s*\d*)\s(.*)$`
/// with regex backtracking mirrored: the `...` skip markers parse with an
/// empty line number. `#[doc(hidden)] pub` for the tests/ suite (see
/// [`ParsedDiffLine`]).
#[doc(hidden)]
pub fn parse_diff_line(line: &str) -> Option<ParsedDiffLine> {
    let mut chars = line.chars();
    let prefix = chars.next()?;
    if !matches!(prefix, '+' | '-' | ' ') {
        return None;
    }
    let rest = &line[prefix.len_utf8()..];
    let ws = rest.len() - rest.trim_start_matches(' ').len();
    let digits = rest[ws..]
        .chars()
        .take_while(|c| c.is_ascii_digit())
        .count();
    let candidate = ws + digits;
    if let Some(sep) = rest[candidate..].chars().next() {
        if sep.is_whitespace() {
            return Some(ParsedDiffLine {
                prefix,
                line_num: rest[..candidate].to_string(),
                content: rest[candidate + sep.len_utf8()..].to_string(),
            });
        }
    }
    // Backtrack to an empty `(\s*\d*)`: the separator follows immediately.
    let sep = rest.chars().next()?;
    if !sep.is_whitespace() {
        return None;
    }
    Some(ParsedDiffLine {
        prefix,
        line_num: String::new(),
        content: rest[sep.len_utf8()..].to_string(),
    })
}

/// `renderDiff` (components/diff.ts:79-147): re-render a display diff
/// (` [n] line` / `-[n] line` / `+[n] line`) with `toolDiffContext` for
/// context lines, `toolDiffRemoved`/`toolDiffAdded` for changes, and the
/// intra-line inverse highlight for a single removed + added pair. An
/// unparseable line keeps the context color verbatim.
pub fn render_diff_text(diff_text: &str) -> String {
    let lines: Vec<&str> = diff_text.split('\n').collect();
    let mut out: Vec<String> = Vec::new();
    let mut i = 0usize;
    while i < lines.len() {
        let Some(parsed) = parse_diff_line(lines[i]) else {
            out.push(with_theme(|theme| {
                theme.fg(ThemeColor::ToolDiffContext, lines[i])
            }));
            i += 1;
            continue;
        };
        if parsed.prefix == '-' {
            // Collect consecutive removed lines, then consecutive added ones.
            let mut removed: Vec<(String, String)> = Vec::new();
            while i < lines.len() {
                match parse_diff_line(lines[i]) {
                    Some(p) if p.prefix == '-' => {
                        removed.push((p.line_num, p.content));
                        i += 1;
                    }
                    _ => break,
                }
            }
            let mut added: Vec<(String, String)> = Vec::new();
            while i < lines.len() {
                match parse_diff_line(lines[i]) {
                    Some(p) if p.prefix == '+' => {
                        added.push((p.line_num, p.content));
                        i += 1;
                    }
                    _ => break,
                }
            }
            if removed.len() == 1 && added.len() == 1 {
                let (removed_line, added_line) = render_intra_line_diff(
                    &super::replace_tabs_cow(&removed[0].1),
                    &super::replace_tabs_cow(&added[0].1),
                );
                out.push(with_theme(|theme| {
                    theme.fg(
                        ThemeColor::ToolDiffRemoved,
                        &format!("-{} {removed_line}", removed[0].0),
                    )
                }));
                out.push(with_theme(|theme| {
                    theme.fg(
                        ThemeColor::ToolDiffAdded,
                        &format!("+{} {added_line}", added[0].0),
                    )
                }));
            } else {
                for (num, content) in &removed {
                    out.push(with_theme(|theme| {
                        theme.fg(
                            ThemeColor::ToolDiffRemoved,
                            &format!("-{num} {}", super::replace_tabs_cow(content)),
                        )
                    }));
                }
                for (num, content) in &added {
                    out.push(with_theme(|theme| {
                        theme.fg(
                            ThemeColor::ToolDiffAdded,
                            &format!("+{num} {}", super::replace_tabs_cow(content)),
                        )
                    }));
                }
            }
        } else if parsed.prefix == '+' {
            out.push(with_theme(|theme| {
                theme.fg(
                    ThemeColor::ToolDiffAdded,
                    &format!(
                        "+{} {}",
                        parsed.line_num,
                        super::replace_tabs_cow(&parsed.content)
                    ),
                )
            }));
            i += 1;
        } else {
            out.push(with_theme(|theme| {
                theme.fg(
                    ThemeColor::ToolDiffContext,
                    &format!(
                        " {} {}",
                        parsed.line_num,
                        super::replace_tabs_cow(&parsed.content)
                    ),
                )
            }));
            i += 1;
        }
    }
    out.join("\n")
}

// --- Truncation warnings (upstream renderers) ------------------------------

/// The shell result text with its truncation footer stripped when the final
/// details prove the footer is duplicated (upstream bash.ts:52-60): a
/// truncated result whose text ends with `]` and whose last `\n\n[` block
/// carries the full output path drops that block — the warning line below
/// renders it instead. When the file could not be written the footer carries
/// the failure reason instead, and the same rule applies (upstream
/// `renderers/bash.ts:44-50` uses `footerMarker = fullOutputPath ?? `
/// `fullOutputError`). `#[doc(hidden)] pub` for
/// `tests/suites/tui_messages_units.rs`.
#[doc(hidden)]
pub fn strip_shell_footer<'a>(output: &'a str, details: Option<&serde_json::Value>) -> &'a str {
    let Some(details) = details else {
        return output;
    };
    let truncated = details
        .get("truncation")
        .and_then(|truncation| truncation.get("truncated"))
        .and_then(serde_json::Value::as_bool)
        .unwrap_or(false);
    let footer_marker = details
        .get("fullOutputPath")
        .and_then(serde_json::Value::as_str)
        .or_else(|| {
            details
                .get("fullOutputError")
                .and_then(serde_json::Value::as_str)
        });
    let Some(footer_marker) = footer_marker else {
        return output;
    };
    if !truncated || !output.ends_with(']') {
        return output;
    }
    let Some(footer_start) = output.rfind("\n\n[") else {
        return output;
    };
    if output[footer_start..].contains(footer_marker) {
        output[..footer_start].trim_end()
    } else {
        output
    }
}

/// The shell `[Full output: …. Truncated: …]` warning line (upstream
/// bash.ts:85-100), warning-colored. `#[doc(hidden)] pub` for
/// `tests/suites/tui_messages_units.rs`.
#[doc(hidden)]
pub fn shell_truncation_warning(details: Option<&serde_json::Value>) -> Option<String> {
    let details = details?;
    let truncation = details.get("truncation");
    let truncated = truncation
        .and_then(|truncation| truncation.get("truncated"))
        .and_then(serde_json::Value::as_bool)
        .unwrap_or(false);
    let full_path = details
        .get("fullOutputPath")
        .and_then(serde_json::Value::as_str);
    let full_error = details
        .get("fullOutputError")
        .and_then(serde_json::Value::as_str);
    if !truncated && full_path.is_none() && full_error.is_none() {
        return None;
    }
    let mut warnings: Vec<String> = Vec::new();
    // Upstream `renderers/bash.ts:73-79`: the path wins; only when the file
    // could not be written does the warning say why instead
    // (`BashToolDetails.fullOutputError`).
    if let Some(path) = full_path {
        warnings.push(format!("Full output: {path}"));
    } else if let Some(error) = full_error {
        warnings.push(format!("Could not save the full output: {error}"));
    }
    if truncated {
        let truncation = truncation?;
        let output_lines = truncation
            .get("outputLines")
            .and_then(serde_json::Value::as_u64)
            .unwrap_or(0);
        if truncation
            .get("truncatedBy")
            .and_then(serde_json::Value::as_str)
            == Some("lines")
        {
            let total_lines = truncation
                .get("totalLines")
                .and_then(serde_json::Value::as_u64)
                .unwrap_or(0);
            warnings.push(format!(
                "Truncated: showing {output_lines} of {total_lines} lines"
            ));
        } else {
            let max_bytes = truncation
                .get("maxBytes")
                .and_then(serde_json::Value::as_u64)
                .unwrap_or(DEFAULT_MAX_BYTES as u64);
            warnings.push(format!(
                "Truncated: {output_lines} lines shown ({} limit)",
                format_size(max_bytes as usize)
            ));
        }
    }
    Some(with_theme(|theme| {
        theme.fg(ThemeColor::Warning, &format!("[{}]", warnings.join(". ")))
    }))
}

/// The read `[Truncated: …]`/`[First line exceeds …]` warning line (upstream
/// read.ts:138-147), warning-colored. `#[doc(hidden)] pub` for
/// `tests/suites/tui_messages_units.rs`.
#[doc(hidden)]
pub fn read_truncation_warning(details: Option<&serde_json::Value>) -> Option<String> {
    let truncation = details?.get("truncation")?;
    if !truncation
        .get("truncated")
        .and_then(serde_json::Value::as_bool)
        .unwrap_or(false)
    {
        return None;
    }
    let output_lines = truncation
        .get("outputLines")
        .and_then(serde_json::Value::as_u64)
        .unwrap_or(0);
    let text = if truncation
        .get("firstLineExceedsLimit")
        .and_then(serde_json::Value::as_bool)
        .unwrap_or(false)
    {
        let max_bytes = truncation
            .get("maxBytes")
            .and_then(serde_json::Value::as_u64)
            .unwrap_or(DEFAULT_MAX_BYTES as u64);
        format!(
            "[First line exceeds {} limit]",
            format_size(max_bytes as usize)
        )
    } else if truncation
        .get("truncatedBy")
        .and_then(serde_json::Value::as_str)
        == Some("lines")
    {
        let total_lines = truncation
            .get("totalLines")
            .and_then(serde_json::Value::as_u64)
            .unwrap_or(0);
        let max_lines = truncation
            .get("maxLines")
            .and_then(serde_json::Value::as_u64)
            .unwrap_or(DEFAULT_MAX_LINES as u64);
        format!(
            "[Truncated: showing {output_lines} of {total_lines} lines ({max_lines} line limit)]"
        )
    } else {
        let max_bytes = truncation
            .get("maxBytes")
            .and_then(serde_json::Value::as_u64)
            .unwrap_or(DEFAULT_MAX_BYTES as u64);
        format!(
            "[Truncated: {output_lines} lines shown ({} limit)]",
            format_size(max_bytes as usize)
        )
    };
    Some(with_theme(|theme| theme.fg(ThemeColor::Warning, &text)))
}

/// The grep/find/ls `[Truncated: …]` warning line (upstream grep.ts:59-67,
/// find.ts:56-63, ls.ts:52-59), warning-colored. `#[doc(hidden)] pub` for
/// `tests/suites/tui_messages_units.rs`.
#[doc(hidden)]
pub fn limited_result_warning(
    kind: LimitedResultKind,
    details: Option<&serde_json::Value>,
) -> Option<String> {
    let details = details?;
    let (limit_key, limit_unit) = match kind {
        LimitedResultKind::Grep => ("matchLimitReached", "matches limit"),
        LimitedResultKind::Find => ("resultLimitReached", "results limit"),
        LimitedResultKind::Ls => ("entryLimitReached", "entries limit"),
    };
    let limit = details.get(limit_key).and_then(serde_json::Value::as_u64);
    let truncation = details.get("truncation");
    let truncated = truncation
        .and_then(|truncation| truncation.get("truncated"))
        .and_then(serde_json::Value::as_bool)
        .unwrap_or(false);
    let lines_truncated = details
        .get("linesTruncated")
        .and_then(serde_json::Value::as_bool)
        .unwrap_or(false);
    if limit.is_none() && !truncated && !lines_truncated {
        return None;
    }
    let mut warnings: Vec<String> = Vec::new();
    if let Some(limit) = limit {
        warnings.push(format!("{limit} {limit_unit}"));
    }
    if truncated {
        let max_bytes = truncation
            .and_then(|truncation| truncation.get("maxBytes"))
            .and_then(serde_json::Value::as_u64)
            .unwrap_or(DEFAULT_MAX_BYTES as u64);
        warnings.push(format!("{} limit", format_size(max_bytes as usize)));
    }
    if lines_truncated {
        warnings.push("some lines truncated".to_string());
    }
    Some(with_theme(|theme| {
        theme.fg(
            ThemeColor::Warning,
            &format!("[Truncated: {}]", warnings.join(", ")),
        )
    }))
}

// --- Edit block rendering (renderers/edit.ts) ------------------------------
