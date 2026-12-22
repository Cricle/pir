use super::*;

/// `!`/`!!` user-bash blocks (upstream `BashExecutionComponent`), detected by
/// the `userBash` display marker the TUI puts into the args (terminal.rs
/// `handle_bash` / `WorkerCommand::Bash`).
pub(crate) fn is_user_bash(tool_name: &str, args: &serde_json::Value) -> bool {
    tool_name == "bash" && args.get("userBash").and_then(serde_json::Value::as_bool) == Some(true)
}

/// Port of `BashExecutionComponent` (components/bash-execution.ts:21-223):
/// Spacer + bashMode(`dim` for `!!`)-framed block; bold `$ <command>` header;
/// collapsed preview of the LAST 20 logical lines, visually truncated to 20
/// lines; a Loader line while running; the `(cancelled)` / `(exit N)` status
/// tail and the hidden-lines expand/collapse hints.
/// Gaps: pir receives no streaming output chunks (the block only shows the
/// Loader, then the final text), and no execution path currently produces a
/// `cancelled` flag; the truncation `Full output: <path>` tail needs
/// `fullOutputPath` (absent → omitted, matching upstream's condition).
/// Every row is written into the canvas (padded in place), so the block
/// allocates no per-frame line `Vec` and no per-row `String`; the uncached
/// builder behind [`render_user_bash`].
pub(crate) fn render_user_bash_rows(
    state: &ToolState,
    width: usize,
    expanded: bool,
    out: &mut Rows<'_>,
) {
    let exclude = state
        .args
        .get("excludeFromContext")
        .and_then(serde_json::Value::as_bool)
        .unwrap_or(false);
    // bash-execution.ts:38 `colorKey` — `dim` for `!!`.
    let color = if exclude {
        ThemeColor::Dim
    } else {
        ThemeColor::BashMode
    };
    let command = state
        .args
        .get("command")
        .and_then(serde_json::Value::as_str)
        .unwrap_or("...");
    let command = sanitize_terminal_text(command);
    let exit_code = state
        .args
        .get("exitCode")
        .and_then(serde_json::Value::as_i64);
    let cancelled = state
        .args
        .get("cancelled")
        .and_then(serde_json::Value::as_bool)
        .unwrap_or(false);
    let content_width = width.saturating_sub(2).max(1);
    // Spacer(1) + top DynamicBorder (bash-execution.ts:42-46).
    out.push("");
    out.push(&with_theme(|theme| {
        theme.fg(color, &"─".repeat(width.max(1)))
    }));
    // Header (bash-execution.ts:141).
    let header = with_theme(|theme| theme.fg(color, &theme.bold(&format!("$ {command}"))));
    for visual in wrap_text_with_ansi(&header, content_width) {
        super::push_prefixed_row(out, " ", &visual, width);
    }
    // Context truncation then the preview slice (bash-execution.ts:124-135).
    let truncated = pir_core::coding_agent::truncate::truncate_tail(
        state.output.as_ref(),
        pir_core::coding_agent::truncate::DEFAULT_MAX_LINES,
        pir_core::coding_agent::truncate::DEFAULT_MAX_BYTES,
    );
    let available: Vec<&str> = if truncated.content.is_empty() {
        Vec::new()
    } else {
        truncated.content.split('\n').collect()
    };
    let preview = &available[available.len().saturating_sub(BASH_EXECUTION_PREVIEW_LINES)..];
    let hidden = available.len() - preview.len();
    if !available.is_empty() {
        if expanded {
            // `new Text(`\n${displayText}`)` (bash-execution.ts:146-149) —
            // the styled lines go into one buffer (the old
            // `map(...).collect::<Vec<_>>().join("\n")` built a `Vec<String>`
            // of them plus a second full copy for the join, per frame).
            let mut display = String::new();
            for (index, line) in available.iter().enumerate() {
                if index > 0 {
                    display.push('\n');
                }
                display.push_str(&with_theme(|theme| theme.fg(ThemeColor::Muted, line)));
            }
            for visual in wrap_text_with_ansi(&format!("\n{display}"), content_width) {
                super::push_prefixed_row(out, " ", &visual, width);
            }
        } else {
            // `truncateToVisualLines(styledInput, PREVIEW_LINES, width,
            // outputPad)` keep end (bash-execution.ts:150-170); the hidden
            // logical lines are reported by the status tail below, not a hint
            // line inside the preview. Same one-buffer styling as above, and
            // the truncation runs against the wrap itself (the helper used to
            // re-wrap the same text and copy the kept tail into a fresh
            // `Vec`, which the canvas path drops).
            let mut styled = String::new();
            for (index, line) in preview.iter().enumerate() {
                if index > 0 {
                    styled.push('\n');
                }
                styled.push_str(&with_theme(|theme| theme.fg(ThemeColor::Muted, line)));
            }
            let visual = wrap_text_with_ansi(&format!("\n{styled}"), content_width);
            let start = visual.len().saturating_sub(BASH_EXECUTION_PREVIEW_LINES);
            for line in &visual[start..] {
                super::push_prefixed_row(out, " ", line, width);
            }
        }
    }
    // Loader / status (bash-execution.ts:173-207).
    if state.pending {
        // `Running... (${keyText("tui.select.cancel")} to cancel)`
        // (bash-execution.ts:52-57) — spinner in the frame color, message
        // muted. pir has no per-component animation timer, so the first
        // spinner frame renders (no animation).
        let mut loader = with_theme(|theme| theme.fg(color, crate::app::spinner_frame(0)));
        loader.push(' ');
        loader.push_str(&with_theme(|theme| {
            theme.fg(ThemeColor::Muted, "Running... (escape/ctrl+c to cancel)")
        }));
        out.push("");
        for visual in wrap_text_with_ansi(&loader, content_width) {
            super::push_prefixed_row(out, " ", &visual, width);
        }
    } else {
        // The blank separator row exists only when a tail renders, so the
        // tail conditions are read before it is claimed (the old code
        // collected the styled tails into a `Vec` per frame to test that).
        let exit_code = exit_code.filter(|code| *code != 0);
        if hidden > 0 || cancelled || exit_code.is_some() {
            out.push("");
            if hidden > 0 {
                let hint = if expanded {
                    with_theme(|theme| {
                        format!(
                            "{}{}{}",
                            theme.fg(ThemeColor::Muted, "("),
                            super::expand_key_hint(theme, "to collapse"),
                            theme.fg(ThemeColor::Muted, ")")
                        )
                    })
                } else {
                    with_theme(|theme| {
                        format!(
                            "{} {} {}",
                            theme.fg(ThemeColor::Muted, &format!("... {hidden} more lines (")),
                            super::expand_key_hint(theme, "to expand"),
                            theme.fg(ThemeColor::Muted, ")")
                        )
                    })
                };
                for visual in wrap_text_with_ansi(&hint, content_width) {
                    super::push_prefixed_row(out, " ", &visual, width);
                }
            }
            if cancelled {
                let tail = with_theme(|theme| theme.fg(ThemeColor::Warning, "(cancelled)"));
                for visual in wrap_text_with_ansi(&tail, content_width) {
                    super::push_prefixed_row(out, " ", &visual, width);
                }
            } else if let Some(code) = exit_code {
                let tail =
                    with_theme(|theme| theme.fg(ThemeColor::Error, &format!("(exit {code})")));
                for visual in wrap_text_with_ansi(&tail, content_width) {
                    super::push_prefixed_row(out, " ", &visual, width);
                }
            }
        }
    }
    // Bottom DynamicBorder (bash-execution.ts:60).
    out.push(&with_theme(|theme| {
        theme.fg(color, &"─".repeat(width.max(1)))
    }));
}

// ---------------------------------------------------------------------------
// Tool execution component — port of `ToolExecutionComponent` (default
// shell) + `truncateToVisualLines` preview behavior.
// ---------------------------------------------------------------------------
