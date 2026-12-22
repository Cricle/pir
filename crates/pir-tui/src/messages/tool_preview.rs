use super::*;

/// `normalizeDisplayText` (render-utils.ts:35): strip carriage returns.
fn normalize_display_text(text: &str) -> String {
    text.replace('\r', "")
}

/// `\n` + the kept lines (highlighted when a language resolves, else in
/// `toolOutput`) + the muted `... (N more lines, ctrl+o to expand)` tail
/// (`formatReadResult` read.ts:131-136; grep.ts:50-55; find.ts:47-52;
/// ls.ts:40-45).
fn preview_text(
    lines: &[&str],
    max_lines: usize,
    expanded: bool,
    leading_newline: bool,
    language: Option<&str>,
) -> String {
    let max = if expanded { lines.len() } else { max_lines };
    let kept = &lines[..max.min(lines.len())];
    let remaining = lines.len() - kept.len();
    let mut body = String::new();
    if leading_newline {
        body.push('\n');
    }
    if language.is_some() {
        // Only the displayed lines are highlighted; the scanner runs over
        // exactly that slice so state (block comments, triple strings) starts
        // at the first visible line.
        let mut source = String::new();
        for (index, line) in kept.iter().enumerate() {
            if index > 0 {
                source.push('\n');
            }
            source.push_str(line);
        }
        let highlighted = with_theme(|theme| {
            syntax::highlight_lines_with_theme(theme, &source, language, ThemeColor::ToolOutput)
        });
        body.push_str(&highlighted.join("\n"));
    } else {
        // Styled straight into the body: the old `map(...).collect::<Vec<_>>()`
        // built a `Vec<String>` of styled lines and `join`ed a second full copy
        // of them, on every frame of every read/grep/find/ls result.
        for (index, line) in kept.iter().enumerate() {
            if index > 0 {
                body.push('\n');
            }
            body.push_str(&with_theme(|theme| theme.fg(ThemeColor::ToolOutput, line)));
        }
    }
    if remaining > 0 {
        body.push_str(&with_theme(|theme| {
            format!(
                "{} {} {}",
                theme.fg(
                    ThemeColor::Muted,
                    &format!("\n... ({remaining} more lines,")
                ),
                super::expand_key_hint(theme, "to expand"),
                theme.fg(ThemeColor::Muted, ")")
            )
        }));
    }
    body
}

/// The read result's highlight language (read.ts:124): only a non-error
/// result with a known path extension resolves one.
pub(crate) fn read_result_language(args: &serde_json::Value) -> Option<&'static str> {
    match super::first_str_arg(args, &["file_path", "path"]) {
        ArgStr::Str(path) => syntax::language_from_path(path),
        _ => None,
    }
}

/// `formatReadResult` (renderers/read.ts:112-148): collapsed success renders
/// NOTHING (only the call line); errors preview up to 10 lines; tabs replaced;
/// trailing blank lines trimmed. A truncated result appends the warning line
/// from `details.truncation` (read.ts:138-147). `language` is the resolved
/// `getLanguageFromPath` id of the read file — upstream highlights only a
/// non-error result and only when the path is known (read.ts:124-125).
pub(crate) fn read_result_body(
    output: &str,
    expanded: bool,
    is_error: bool,
    details: Option<&serde_json::Value>,
    language: Option<&str>,
) -> Option<String> {
    if !expanded && !is_error {
        return None;
    }
    let replaced = super::replace_tabs_cow(output);
    let mut lines: Vec<&str> = replaced.split('\n').collect();
    // `trimTrailingEmptyLines` (read.ts:39-45).
    while lines.last().is_some_and(|line| line.is_empty()) {
        lines.pop();
    }
    if lines.is_empty() {
        return None;
    }
    let mut body = preview_text(&lines, READ_PREVIEW_LINES, expanded, true, language);
    if let Some(warning) = read_truncation_warning(details) {
        body.push('\n');
        body.push_str(&warning);
    }
    Some(body)
}

/// `formatGrepResult` (renderers/grep.ts:36-69) / `formatFindResult`
/// (find.ts:33-64) / `formatLsResult` (ls.ts:26-57): trimmed output, plain
/// `toolOutput` lines, tool-specific collapsed caps (15 / 20 / 20), and the
/// `[Truncated: …]` warning line from the limited-result details.
pub(crate) fn trimmed_result_body(
    output: &str,
    max_lines: usize,
    expanded: bool,
    kind: LimitedResultKind,
    details: Option<&serde_json::Value>,
) -> Option<String> {
    let trimmed = output.trim();
    let mut body = if trimmed.is_empty() {
        String::new()
    } else {
        let replaced = super::replace_tabs_cow(trimmed);
        let lines: Vec<&str> = replaced.split('\n').collect();
        preview_text(&lines, max_lines, expanded, true, None)
    };
    if let Some(warning) = limited_result_warning(kind, details) {
        body.push('\n');
        body.push_str(&warning);
    }
    if body.is_empty() {
        return None;
    }
    Some(body)
}

/// `formatWriteResult` (renderers/write.ts:128-143): the FILE CONTENT is
/// rendered by the call block (`formatWriteCall`, write.ts:96-127, see
/// [`write_call_text`]); the result only shows error text in the error color,
/// nothing on success.
pub(crate) fn write_result_body(output: &str, is_error: bool) -> Option<String> {
    if !is_error || output.is_empty() {
        return None;
    }
    Some(format!(
        "\n{}",
        with_theme(|theme| theme.fg(ThemeColor::Error, output))
    ))
}

impl WritePreviewCache {
    fn capture(args: &Arc<serde_json::Value>) -> Self {
        let (needs_normalization, head, head_lines, total) = match super::str_arg(args, "content") {
            ArgStr::Str(content) if !content.is_empty() => {
                let needs_normalization = content.contains('\r') || content.contains('\t');
                let normalized: Cow<'_, str> = if needs_normalization {
                    Cow::Owned(super::replace_tabs(&normalize_display_text(content)))
                } else {
                    Cow::Borrowed(content)
                };
                // `split('\n')` semantics (a trailing newline yields a final
                // empty element) with the trailing empties trimmed exactly
                // like the uncached formatter.
                let mut first: Vec<&str> = Vec::with_capacity(WRITE_PREVIEW_LINES);
                let mut count = 0usize;
                let mut last_non_empty = 0usize;
                for line in normalized.split('\n') {
                    count += 1;
                    if !line.is_empty() {
                        last_non_empty = count;
                    }
                    if first.len() < WRITE_PREVIEW_LINES {
                        first.push(line);
                    }
                }
                let head_lines = first.len().min(last_non_empty);
                let mut head = String::new();
                for (index, line) in first[..head_lines].iter().enumerate() {
                    if index > 0 {
                        head.push('\n');
                    }
                    head.push_str(line);
                }
                (needs_normalization, head, head_lines, last_non_empty)
            }
            _ => (false, String::new(), 0, 0),
        };
        Self {
            args: Arc::clone(args),
            needs_normalization,
            head,
            head_lines,
            total,
        }
    }
}

/// `formatWriteCall` (renderers/write.ts:96-127): header + `\n\n` + the file
/// content (collapsed cap 10 lines, `... (N more lines, T total, ctrl+o to
/// expand)`), tabs replaced, `\r` removed, trailing blank lines trimmed; an
/// invalid non-string content arg shows the error note. A recognized file
/// path highlights the displayed lines (write.ts:111-123); an unknown path
/// keeps `toolOutput`.
///
/// The content scan is memoized per args `Arc` ([`WritePreviewCache`]): the
/// collapsed preview styles the cached head instead of normalizing and
/// splitting the whole content again. Expanded mode shows every line by
/// definition, so it re-normalizes (the memo deliberately does not retain a
/// second copy of the file).
pub(crate) fn write_call_text(
    args: &Arc<serde_json::Value>,
    expanded: bool,
    preview_cache: &mut Option<WritePreviewCache>,
) -> String {
    let mut text = format_tool_call_line("write", args, expanded);
    // `rawPath ? getLanguageFromPath(rawPath) : undefined` (write.ts:111).
    let language = match super::first_str_arg(args, &["file_path", "path"]) {
        ArgStr::Str(path) => syntax::language_from_path(path),
        _ => None,
    };
    match super::str_arg(args, "content") {
        ArgStr::Invalid => {
            text.push_str(&format!(
                "\n\n{}",
                with_theme(
                    |theme| theme.fg(ThemeColor::Error, "[invalid content arg - expected string]")
                )
            ));
        }
        ArgStr::Str(content) if !content.is_empty() => {
            if !preview_cache
                .as_ref()
                .is_some_and(|cache| Arc::ptr_eq(&cache.args, args))
            {
                *preview_cache = Some(WritePreviewCache::capture(args));
            }
            // The branch above always fills the cache for a non-empty string
            // content; the early return keeps this fallible shape explicit
            // instead of asserting on it.
            let Some(preview) = preview_cache.as_ref() else {
                return text;
            };
            let mut styled = String::new();
            match language {
                Some(language) if expanded => {
                    let normalized: Cow<'_, str> = if preview.needs_normalization {
                        Cow::Owned(super::replace_tabs(&normalize_display_text(content)))
                    } else {
                        Cow::Borrowed(content)
                    };
                    // `lines[..total]` — every kept line, same as the
                    // uncached path (`max == total` when expanded).
                    let mut source = String::new();
                    if preview.total > 0 {
                        for (index, line) in normalized.split('\n').take(preview.total).enumerate()
                        {
                            if index > 0 {
                                source.push('\n');
                            }
                            source.push_str(line);
                        }
                        let highlighted = with_theme(|theme| {
                            syntax::highlight_lines_with_theme(
                                theme,
                                &source,
                                Some(language),
                                ThemeColor::ToolOutput,
                            )
                        });
                        styled.push_str(&highlighted.join("\n"));
                    }
                }
                Some(language) => {
                    // Only the displayed head is highlighted (the scanner
                    // starts at line 1, so block state is still correct).
                    if preview.head_lines > 0 {
                        let highlighted = with_theme(|theme| {
                            syntax::highlight_lines_with_theme(
                                theme,
                                &preview.head,
                                Some(language),
                                ThemeColor::ToolOutput,
                            )
                        });
                        styled.push_str(&highlighted.join("\n"));
                    }
                }
                None => {
                    // One pass into a single buffer (the old `collect` + `join`
                    // pair allocated a `Vec<String>` and a second copy of the
                    // kept lines on every frame).
                    if expanded {
                        let normalized: Cow<'_, str> = if preview.needs_normalization {
                            Cow::Owned(super::replace_tabs(&normalize_display_text(content)))
                        } else {
                            Cow::Borrowed(content)
                        };
                        for (index, line) in normalized.split('\n').take(preview.total).enumerate()
                        {
                            if index > 0 {
                                styled.push('\n');
                            }
                            styled.push_str(&with_theme(|theme| {
                                theme.fg(ThemeColor::ToolOutput, line)
                            }));
                        }
                    } else {
                        for (index, line) in preview
                            .head
                            .split('\n')
                            .take(preview.head_lines)
                            .enumerate()
                        {
                            if index > 0 {
                                styled.push('\n');
                            }
                            styled.push_str(&with_theme(|theme| {
                                theme.fg(ThemeColor::ToolOutput, line)
                            }));
                        }
                    }
                }
            }
            text.push_str(&format!("\n\n{styled}"));
            let remaining = if expanded {
                0
            } else {
                preview.total - preview.head_lines
            };
            if remaining > 0 {
                let total = preview.total;
                text.push_str(&with_theme(|theme| {
                    format!(
                        "{} {} {}",
                        theme.fg(
                            ThemeColor::Muted,
                            &format!("\n... ({remaining} more lines, {total} total,")
                        ),
                        super::expand_key_hint(theme, "to expand"),
                        theme.fg(ThemeColor::Muted, ")")
                    )
                }));
            }
        }
        _ => {}
    }
    text
}

/// `typeof args.path === "string" ? args.path : typeof args.file_path ===/// "string" ? args.file_path : null`, then a truthy check (upstream).
pub fn edit_preview_input(args: &serde_json::Value) -> Option<EditPreviewInput> {
    let path = match args.get("path") {
        Some(serde_json::Value::String(path)) => path.as_str(),
        _ => match args.get("file_path") {
            Some(serde_json::Value::String(path)) => path.as_str(),
            _ => return None,
        },
    };
    if path.is_empty() {
        return None;
    }
    let mut edits: Vec<(String, String, bool)> = Vec::new();
    if let Some(array) = args.get("edits").and_then(serde_json::Value::as_array) {
        if !array.is_empty() {
            let valid = array.iter().all(|entry| {
                matches!(entry.get("oldText"), Some(serde_json::Value::String(_)))
                    && matches!(entry.get("newText"), Some(serde_json::Value::String(_)))
            });
            if valid {
                for entry in array {
                    let old = entry.get("oldText").and_then(serde_json::Value::as_str);
                    let new = entry.get("newText").and_then(serde_json::Value::as_str);
                    let replace_all = entry
                        .get("replaceAll")
                        .and_then(serde_json::Value::as_bool)
                        .unwrap_or(false);
                    if let (Some(old), Some(new)) = (old, new) {
                        edits.push((old.to_string(), new.to_string(), replace_all));
                    }
                }
            }
        }
    }
    if edits.is_empty() {
        match (
            args.get("oldText").and_then(serde_json::Value::as_str),
            args.get("newText").and_then(serde_json::Value::as_str),
        ) {
            (Some(old), Some(new)) => edits.push((old.to_string(), new.to_string(), false)),
            _ => return None,
        }
    }
    let args_key = serde_json::json!({
        "path": path,
        "edits": edits
            .iter()
            .map(|(old, new, replace_all)| serde_json::json!({
                "oldText": old,
                "newText": new,
                "replaceAll": replace_all,
            }))
            .collect::<Vec<_>>(),
    })
    .to_string();
    Some(EditPreviewInput {
        path: path.to_string(),
        edits,
        args_key,
    })
}
