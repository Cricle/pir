use super::*;

/// String field of a `tasks[]`/`chain[]` entry, `""` when absent.
pub(crate) fn subagent_field<'a>(value: &'a serde_json::Value, key: &str) -> &'a str {
    value
        .get(key)
        .and_then(serde_json::Value::as_str)
        .unwrap_or("")
}

/// `renderCall`'s task/step preview truncation (upstream `slice(0, N)` +
/// `...`), counted in characters so a multi-byte task cannot split a glyph.
pub(crate) fn subagent_task_preview(task: &str, limit: usize) -> String {
    if task.chars().count() > limit {
        let mut preview: String = task.chars().take(limit).collect();
        preview.push_str("...");
        preview
    } else {
        task.to_owned()
    }
}

fn subagent_usage_count(usage: &serde_json::Value, key: &str) -> u64 {
    usage
        .get(key)
        .and_then(|value| {
            value
                .as_u64()
                .or_else(|| value.as_f64().map(|count| count.max(0.0) as u64))
        })
        .unwrap_or(0)
}

/// Per-result usage line (upstream `formatUsageStats(usage, model)`,
/// examples/extensions/subagent/index.ts:46-70) used by the expanded
/// chain/parallel view.
fn subagent_format_usage(usage: &serde_json::Value, model: Option<&str>) -> Option<String> {
    let turns = subagent_usage_count(usage, "turns");
    let input = subagent_usage_count(usage, "input");
    let output = subagent_usage_count(usage, "output");
    let cache_read = subagent_usage_count(usage, "cacheRead");
    let cache_write = subagent_usage_count(usage, "cacheWrite");
    let cost = usage
        .get("cost")
        .and_then(serde_json::Value::as_f64)
        .unwrap_or(0.0);
    let context_tokens = subagent_usage_count(usage, "contextTokens");
    let mut parts = Vec::new();
    if turns > 0 {
        parts.push(format!("{turns} turn{}", if turns > 1 { "s" } else { "" }));
    }
    if input > 0 {
        parts.push(format!("↑{}", pir_core::text::format_tokens(input)));
    }
    if output > 0 {
        parts.push(format!("↓{}", pir_core::text::format_tokens(output)));
    }
    if cache_read > 0 {
        parts.push(format!("R{}", pir_core::text::format_tokens(cache_read)));
    }
    if cache_write > 0 {
        parts.push(format!("W{}", pir_core::text::format_tokens(cache_write)));
    }
    if cost != 0.0 {
        parts.push(format!("${cost:.4}"));
    }
    if context_tokens > 0 {
        parts.push(format!(
            "ctx:{}",
            pir_core::text::format_tokens(context_tokens)
        ));
    }
    if let Some(model) = model.filter(|model| !model.is_empty()) {
        parts.push(model.to_owned());
    }
    if parts.is_empty() {
        None
    } else {
        Some(parts.join(" "))
    }
}

/// Aggregate usage footer for a settled multi-task batch (upstream
/// `aggregateUsage` + `formatUsageStats`, examples/extensions/subagent/
/// index.ts:46-70,848-860). Single-mode results keep the per-result body only.
fn subagent_total_usage(details: &serde_json::Value) -> Option<String> {
    let results = details.get("results")?.as_array()?;
    if results.is_empty() {
        return None;
    }
    let (mut input, mut output, mut cache_read, mut cache_write) = (0u64, 0u64, 0u64, 0u64);
    let (mut cost, mut turns) = (0.0f64, 0u64);
    for result in results {
        // M31: a subagent result without a usage object (a failed child, an
        // in-progress run, an older transcript) must be SKIPPED, not abort
        // the whole total. `?` here returned None from the entire function,
        // hiding the usage of every sibling that did report it.
        let Some(usage) = result.get("usage") else {
            continue;
        };
        input += subagent_usage_count(usage, "input");
        output += subagent_usage_count(usage, "output");
        cache_read += subagent_usage_count(usage, "cacheRead");
        cache_write += subagent_usage_count(usage, "cacheWrite");
        turns += subagent_usage_count(usage, "turns");
        cost += usage
            .get("cost")
            .and_then(serde_json::Value::as_f64)
            .unwrap_or(0.0);
    }
    let mut parts = Vec::new();
    if turns > 0 {
        parts.push(format!("{turns} turn{}", if turns > 1 { "s" } else { "" }));
    }
    if input > 0 {
        parts.push(format!("↑{}", pir_core::text::format_tokens(input)));
    }
    if output > 0 {
        parts.push(format!("↓{}", pir_core::text::format_tokens(output)));
    }
    if cache_read > 0 {
        parts.push(format!("R{}", pir_core::text::format_tokens(cache_read)));
    }
    if cache_write > 0 {
        parts.push(format!("W{}", pir_core::text::format_tokens(cache_write)));
    }
    if cost != 0.0 {
        parts.push(format!("${cost:.4}"));
    }
    if parts.is_empty() {
        None
    } else {
        Some(parts.join(" "))
    }
}

fn subagent_content_text(content: &serde_json::Value) -> String {
    let Some(parts) = content.as_array() else {
        return content.as_str().unwrap_or("").to_owned();
    };
    let mut text = String::new();
    for part in parts {
        let kind = part
            .get("type")
            .and_then(serde_json::Value::as_str)
            .unwrap_or("");
        if kind == "text" {
            if !text.is_empty() {
                text.push('\n');
            }
            text.push_str(
                part.get("text")
                    .and_then(serde_json::Value::as_str)
                    .unwrap_or(""),
            );
        } else if kind == "toolCall" {
            if !text.is_empty() {
                text.push('\n');
            }
            text.push_str("→ ");
            text.push_str(
                part.get("name")
                    .and_then(serde_json::Value::as_str)
                    .unwrap_or("tool"),
            );
        }
    }
    text
}

/// Render the child transcript body of a `subagent` tool result (single,
/// parallel and chain shapes). `#[doc(hidden)] pub` (with
/// [`format_tool_call_line`] already public): `tests/suites/tui_messages_units.rs`
/// asserts the rendered wording, usage footer and collapsed row cap, and no
/// other surface keeps those assertions unweakened.
#[doc(hidden)]
pub fn subagent_result_body(
    details: Option<&serde_json::Value>,
    expanded: bool,
    width: usize,
) -> Option<String> {
    let details = details?;
    let results = details.get("results")?.as_array()?;
    let mode = details
        .get("mode")
        .and_then(serde_json::Value::as_str)
        .unwrap_or("");
    let running = results.iter().any(|result| {
        result.get("pending").and_then(serde_json::Value::as_bool) == Some(true)
            || result.get("exitCode").and_then(serde_json::Value::as_i64) == Some(-1)
    });
    // The collapsed row (`ctrl+o` off) is the transcript's default posture and
    // must stay one line per run: a subagent now runs in the background by
    // default, so its child conversation belongs in the full-screen view
    // (`ctrl+shift+s`), not inline in the parent transcript. Expansion keeps
    // the previous body verbatim, which is also the view an existing test
    // asserts.
    let mut lines = Vec::new();
    for (index, result) in results.iter().enumerate() {
        let agent = result
            .get("agent")
            .and_then(serde_json::Value::as_str)
            .unwrap_or("subagent");
        let task = result
            .get("task")
            .and_then(serde_json::Value::as_str)
            .unwrap_or("");
        let pending = result.get("pending").and_then(serde_json::Value::as_bool) == Some(true)
            || result.get("exitCode").and_then(serde_json::Value::as_i64) == Some(-1);
        // `isFailedResult` (index.ts:180-182): non-zero exit or an error /
        // aborted stop reason counts as failure.
        let failed = !pending
            && (result
                .get("exitCode")
                .and_then(serde_json::Value::as_i64)
                .is_some_and(|code| code != 0)
                || matches!(
                    result.get("stopReason").and_then(serde_json::Value::as_str),
                    Some("error" | "aborted")
                ));
        // Upstream `renderResult` row headers are `─── Step N: agent <icon>`
        // (chain) and `─── agent <icon>` (parallel), with ⏳ while running
        // and ✓ / ✗ once settled (index.ts:880-885, 898-922, 946-953,
        // 986-1012, 1020-1040). Single mode keeps this surface's compact
        // `● agent · status` line.
        match mode {
            "chain" => {
                let step = result
                    .get("step")
                    .and_then(serde_json::Value::as_u64)
                    .unwrap_or(index as u64 + 1);
                let icon = if pending {
                    "⏳"
                } else if failed {
                    "✗"
                } else {
                    "✓"
                };
                lines.push(format!("─── Step {step}: {agent} {icon}"));
            }
            "parallel" => {
                let icon = if pending {
                    "⏳"
                } else if failed {
                    "✗"
                } else {
                    "✓"
                };
                lines.push(format!("─── {agent} {icon}"));
            }
            _ => {
                let status = if pending {
                    "running"
                } else if failed {
                    "failed"
                } else {
                    "done"
                };
                lines.push(format!("● {agent} · {status}"));
            }
        }
        if !task.is_empty() {
            lines.push(format!("  {task}"));
        }
        if let Some(error) = result
            .get("errorMessage")
            .and_then(serde_json::Value::as_str)
        {
            lines.push(format!("  error: {error}"));
        }
        let mut rendered_messages = 0usize;
        if expanded {
            if let Some(messages) = result.get("messages").and_then(serde_json::Value::as_array) {
                for message in messages {
                    let role = message
                        .get("role")
                        .and_then(serde_json::Value::as_str)
                        .unwrap_or("message");
                    // Upstream `getDisplayItems` (examples/extensions/subagent/
                    // index.ts:204-215) only shows assistant text/toolCall; a
                    // child toolResult (which may be a 50 KB spilled body) and
                    // system prompts are never rendered in the panel.
                    if matches!(role, "toolResult" | "system") {
                        continue;
                    }
                    let text = subagent_content_text(
                        message.get("content").unwrap_or(&serde_json::Value::Null),
                    );
                    if text.trim().is_empty() {
                        continue;
                    }
                    rendered_messages += 1;
                    // Split embedded newlines into separate display lines so
                    // the visual-row cap below cannot be bypassed by one JSON
                    // string containing thousands of lines.
                    for (index, part) in text.split('\n').enumerate() {
                        let part = part.trim_end_matches('\r');
                        if index == 0 {
                            lines.push(format!("  {role}: {part}"));
                        } else {
                            lines.push(format!("  {part}"));
                        }
                    }
                }
            }
        }
        if rendered_messages == 0 {
            lines.push(format!(
                "  {}",
                if !expanded {
                    // The collapsed row does not carry the child conversation
                    // (a background run's transcript lives in the full-screen
                    // view); the hint is what tells the user where it went.
                    if pending {
                        "(running · ctrl+shift+s shows the subagent conversation)"
                    } else {
                        "(ctrl+shift+s shows the subagent conversation)"
                    }
                } else if pending {
                    "(running...)"
                } else {
                    "(no output)"
                }
            ));
        }
        // Per-result usage line (upstream `formatUsageStats(r.usage, r.model)`):
        // expanded chain steps / parallel tasks (index.ts:920-922, 1006-1008),
        // and every settled single-mode result in both views (index.ts:826-849
        // — collapsed appends it to the text, expanded adds a spacer + Text).
        // Running entries never print usage; single mode has no `Total:`
        // aggregate (that footer is chain/parallel only).
        let show_usage = (expanded && matches!(mode, "chain" | "parallel"))
            || (!matches!(mode, "chain" | "parallel") && !pending);
        if show_usage {
            if let Some(usage) = result.get("usage").and_then(|usage| {
                subagent_format_usage(
                    usage,
                    result.get("model").and_then(serde_json::Value::as_str),
                )
            }) {
                lines.push(format!(
                    "  {}",
                    with_theme(|theme| theme.fg(ThemeColor::Dim, &usage))
                ));
            }
        }
    }
    if lines.is_empty() {
        return None;
    }
    let mut body = lines.join("\n");
    // Collapse by display rows, not source newlines: a single message line
    // that wraps across the terminal or a text node with embedded newlines
    // must still respect the 32-row preview cap.
    if !expanded {
        let visual = wrap_text_with_ansi(&body, width);
        if visual.len() > 32 {
            let remaining = visual.len() - 32;
            body = visual[..32].join("\n");
            body.push_str(&format!("\n… ({remaining} more lines, ctrl+o to expand)"));
        }
    }
    // A settled parallel/chain batch appends the aggregated usage footer
    // (upstream `Total: …`, examples/extensions/subagent/index.ts:916-918,
    // 1001-1012, 1025-1028); a running batch has no total yet.
    if matches!(mode, "parallel" | "chain") && !running {
        if let Some(usage) = subagent_total_usage(details) {
            body.push_str("\n\n");
            body.push_str(&with_theme(|theme| {
                theme.fg(ThemeColor::Dim, &format!("Total: {usage}"))
            }));
        }
    }
    Some(body)
}

pub(crate) fn render_result_section(
    state: &ToolState,
    ctx: &ResultSectionCtx<'_>,
    out: &mut Rows<'_>,
) {
    let ResultSectionCtx {
        is_shell,
        is_timed,
        expanded,
        width,
        bg_open,
        bg_close,
    } = *ctx;
    // Box content width (Box.render → Math.max(1, width - paddingX * 2),
    // box.ts:105) — the body wraps to this before the painted rows are padded
    // back to the full width.
    let content_width = width.saturating_sub(2).max(1);
    // Upstream bash.ts:104-110 appends the Elapsed/Took footer unconditionally
    // on the shell path, so a pending shell block still renders its section.
    if !state.pending || is_timed || state.tool_name == "subagent" {
        if is_shell {
            // `rebuildBashResultRenderComponent` (renderers/bash.ts:38-110)
            // — output trimmed; a finalized truncated result's duplicated
            // footer is stripped (the warning line carries it instead);
            // collapsed keeps the last BASH_PREVIEW_LINES visual lines
            // (`keep: "end"`).
            let output = strip_shell_footer(state.output.trim(), state.details.as_deref());
            // Ctrl+O on a truncated result previews the spill file through a
            // read-only mmap: only the bounded line range is copied, the
            // 64 MiB-capped file is never materialized as one `String`.
            let spill_body = if expanded {
                super::spill_expand_preview(state.details.as_deref())
            } else {
                None
            };
            if let Some(body) = spill_body {
                super::push_painted_blank_row(out, bg_open, bg_close, width);
                for line in wrap_text_with_ansi(&body, content_width) {
                    super::push_painted_row(out, bg_open, bg_close, " ", &line, width);
                }
            } else if !output.is_empty() {
                // Styled in one pass into a single buffer: the old
                // `map(...).collect::<Vec<_>>().join("\n")` built a
                // `Vec<String>` of styled lines plus a second full copy of
                // the output for the join, on every frame.
                // A blocked call is a one-line "awaiting a decision" row:
                // keep the first line only when collapsed so the model-facing
                // STOP instructions do not fill the box.
                let blocked_output = state.blocked;
                let tone = if blocked_output {
                    ThemeColor::Warning
                } else {
                    ThemeColor::ToolOutput
                };
                let mut styled = String::with_capacity(output.len());
                for (index, line) in output.lines().enumerate() {
                    if blocked_output && !expanded && index > 0 {
                        break;
                    }
                    if index > 0 {
                        styled.push('\n');
                    }
                    styled.push_str(&with_theme(|theme| theme.fg(tone, line)));
                }
                let visual = wrap_text_with_ansi(&styled, content_width);
                if expanded {
                    // `new Text(`\n${styledOutput}`)` — blank line + all output.
                    // Box spacer rows are padded to the full width before the
                    // background applies (upstream Box.render → applyBg("", width)).
                    super::push_painted_blank_row(out, bg_open, bg_close, width);
                    for line in &visual {
                        super::push_painted_row(out, bg_open, bg_close, " ", line, width);
                    }
                } else {
                    // Spacer(1) + VisualLinePreview { keep: "end" } — the
                    // hint precedes the kept lines. The truncation runs
                    // against the wrap above (`truncate_to_visual_lines`
                    // re-wrapped `styled` and copied the kept tail into a
                    // fresh `Vec`): the collapsed branch used to wrap the
                    // whole shell output twice per frame and drop the first
                    // result.
                    super::push_painted_blank_row(out, bg_open, bg_close, width);
                    let (kept, skipped): (&[String], usize) = if visual.len() <= BASH_PREVIEW_LINES
                    {
                        (&visual, 0)
                    } else {
                        let skipped = visual.len() - BASH_PREVIEW_LINES;
                        (&visual[skipped..], skipped)
                    };
                    if skipped > 0 {
                        let hint = with_theme(|theme| super::earlier_lines_hint(theme, skipped));
                        for line in wrap_text_with_ansi(&hint, content_width) {
                            super::push_painted_row(out, bg_open, bg_close, " ", &line, width);
                        }
                    }
                    for line in kept {
                        super::push_painted_row(out, bg_open, bg_close, " ", line, width);
                    }
                }
            }
            // Truncation warnings (renderers/bash.ts:85-100): the
            // `[Full output: …. Truncated: …]` line, warning-colored.
            if let Some(warning) = shell_truncation_warning(state.details.as_deref()) {
                super::push_painted_blank_row(out, bg_open, bg_close, width);
                for line in wrap_text_with_ansi(&warning, content_width) {
                    super::push_painted_row(out, bg_open, bg_close, " ", &line, width);
                }
            }
        } else {
            // Per-tool result renderer (`renderResult` of
            // renderers/{read,write,grep,find,ls}.ts) — each returns
            // its own body (with the upstream leading `\n` where the
            // renderer emits one); tools without a builtin renderer keep
            // `createResultFallback` (tool-execution.ts:146-160).
            let specialized = matches!(
                state.tool_name.as_str(),
                "read" | "write" | "grep" | "find" | "ls" | "subagent"
            );
            let body = if specialized {
                match state.tool_name.as_str() {
                    "read" => super::read_result_body(
                        &state.output,
                        expanded,
                        state.is_error,
                        state.details.as_deref(),
                        if state.is_error {
                            None
                        } else {
                            super::read_result_language(&state.args)
                        },
                    ),
                    "write" => super::write_result_body(&state.output, state.is_error),
                    "grep" => super::trimmed_result_body(
                        &state.output,
                        GREP_PREVIEW_LINES,
                        expanded,
                        LimitedResultKind::Grep,
                        state.details.as_deref(),
                    ),
                    "find" => super::trimmed_result_body(
                        &state.output,
                        FIND_PREVIEW_LINES,
                        expanded,
                        LimitedResultKind::Find,
                        state.details.as_deref(),
                    ),
                    "ls" => super::trimmed_result_body(
                        &state.output,
                        LS_PREVIEW_LINES,
                        expanded,
                        LimitedResultKind::Ls,
                        state.details.as_deref(),
                    ),
                    "subagent" => {
                        subagent_result_body(state.details.as_deref(), expanded, content_width)
                    }
                    _ => None,
                }
            } else {
                None
            };
            match body {
                Some(body) => {
                    for line in wrap_text_with_ansi(&body, content_width) {
                        super::push_painted_row(out, bg_open, bg_close, " ", &line, width);
                    }
                }
                None if !specialized => {
                    // `createResultFallback` (tool-execution.ts:146-160):
                    // output lines in toolOutput, collapsed keeps the first
                    // FALLBACK_PREVIEW_LINES LOGICAL lines and appends the
                    // "... (N more lines, ctrl+o to expand)" hint.
                    let output = state.output.as_ref();
                    if !output.is_empty() {
                        // Line counts and the first `kept` lines off the
                        // iterator: the old `collect::<Vec<&str>>()` built
                        // a pointer array for the whole output — a result
                        // can be thousands of lines — on every frame.
                        let total = output.lines().count();
                        let max = if expanded {
                            total
                        } else if state.blocked {
                            // A blocked call collapses to its first line: a
                            // one-line "awaiting a decision" summary.
                            1
                        } else {
                            FALLBACK_PREVIEW_LINES
                        };
                        let kept_len = max.min(total);
                        let remaining = total - kept_len;
                        // Same one-pass styling as the shell branch: no
                        // `Vec<String>` + `join` copy of the kept lines
                        // per frame.
                        let mut styled = String::with_capacity(
                            output
                                .lines()
                                .take(kept_len)
                                .map(|line| line.len() + 1)
                                .sum(),
                        );
                        let style_line = |line: &str| {
                            with_theme(|theme| {
                                theme.fg(
                                    if state.blocked {
                                        ThemeColor::Warning
                                    } else {
                                        ThemeColor::ToolOutput
                                    },
                                    line,
                                )
                            })
                        };
                        for (index, line) in output.lines().take(kept_len).enumerate() {
                            if index > 0 {
                                styled.push('\n');
                            }
                            styled.push_str(&style_line(line));
                        }
                        if remaining > 0 {
                            styled.push('\n');
                            styled.push_str(&with_theme(|theme| {
                                super::more_lines_hint(theme, remaining)
                            }));
                        }
                        for line in wrap_text_with_ansi(&styled, content_width) {
                            super::push_painted_row(out, bg_open, bg_close, " ", &line, width);
                        }
                    }
                }
                None => {}
            }
        }
    }
}
