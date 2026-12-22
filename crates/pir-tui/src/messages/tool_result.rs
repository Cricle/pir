use super::*;

/// Whether the block's edit preview is valid — its `argsKey` still matches the
/// block's current args (upstream `previewArgsKey` guard). The args→`argsKey`
/// parse is memoized on the args `Arc` ([`PreviewKeyCache`]), so the guard
/// costs a pointer compare per frame instead of re-copying and re-serializing
/// every edit in the call.
fn preview_is_current(state: &mut ToolState) -> bool {
    if state.preview.is_none() {
        return false;
    }
    let stale_memo = !matches!(
        state.preview_key.as_ref(),
        Some(cache) if Arc::ptr_eq(&cache.args, &state.args)
    );
    if stale_memo {
        let args_key = edit_preview_input(&state.args).map(|input| input.args_key);
        state.preview_key = Some(PreviewKeyCache {
            args: Arc::clone(&state.args),
            args_key,
        });
    }
    state
        .preview_key
        .as_ref()
        .and_then(|cache| cache.args_key.as_deref())
        == state
            .preview
            .as_ref()
            .map(|preview| preview.args_key.as_str())
}

/// `formatEditResult` (renderers/edit.ts:87-114) for the section BELOW the
/// edit box (upstream result component, unpainted): the error text (unless it
/// merely repeats the preview error), or the result diff (unless it equals
/// the preview diff).
fn edit_result_section(
    state: &ToolState,
    preview_diff: Option<&str>,
    preview_error: Option<&str>,
) -> Option<String> {
    if state.is_error {
        let error_text = state.output.trim_end();
        if error_text.is_empty() || Some(error_text) == preview_error {
            return None;
        }
        let tone = if state.blocked {
            ThemeColor::Warning
        } else {
            ThemeColor::Error
        };
        return Some(with_theme(|theme| theme.fg(tone, error_text)));
    }
    let result_diff = state
        .details
        .as_deref()
        .and_then(|details| details.get("diff"))
        .and_then(serde_json::Value::as_str);
    let result_diff = result_diff?;
    if Some(result_diff) == preview_diff {
        return None;
    }
    Some(render_diff_text(result_diff))
}

/// The memoized [`render_diff_text`] body for `diff`, stored in the block's
/// own `Mutex<ToolState>` slot ([`PreviewDiffCache`], no extra lock). The
/// generation is read BEFORE the render: an install that landed mid-render
/// leaves the entry tagged with the older generation, so the next frame
/// misses and re-renders instead of serving mixed-palette lines (generations
/// are never reused; the same ordering the other generation-keyed caches in
/// this module rely on).
fn preview_diff_text(slot: &mut Option<PreviewDiffCache>, diff: &str) -> String {
    let generation = Theme::generation();
    let hit = slot
        .as_ref()
        .filter(|cache| cache.theme_generation == generation && cache.diff == diff);
    if let Some(cache) = hit {
        return cache.text.clone();
    }
    let text = render_diff_text(diff);
    *slot = Some(PreviewDiffCache {
        diff: diff.to_string(),
        theme_generation: generation,
        text: text.clone(),
    });
    text
}

/// The edit tool's `renderShell: "self"` block (renderers/edit.ts): the box
/// IS the call component — it owns its background (`getEditHeaderBg`:
/// success/error as soon as the preview resolves) and padding — while the
/// result section renders below the box, unpainted. Every row is written
/// into the canvas (padded/painted in place), so the block allocates no
/// per-frame line `Vec` and no per-row `String`.
pub(crate) fn render_edit_block(
    state: &mut ToolState,
    width: usize,
    expanded: bool,
    out: &mut Rows<'_>,
) {
    // The background pair is resolved from copies of the phase inputs BEFORE
    // the `preview` borrow below (the block's background memo needs `&mut
    // state`, and the preview borrow lives until the end of the render). Same
    // decision table as the direct `match preview { … }`: a current preview
    // paints success (error when it failed), otherwise the pending/settled
    // phase.
    let preview_current = preview_is_current(state);
    let preview_failed =
        preview_current && state.preview.as_ref().is_some_and(|p| p.error.is_some());
    let bg_color = if preview_current {
        if preview_failed {
            ThemeColor::ToolErrorBg
        } else {
            ThemeColor::ToolSuccessBg
        }
    } else if state.pending {
        ThemeColor::ToolPendingBg
    } else if state.blocked {
        ThemeColor::ToolBlockedBg
    } else if state.is_error {
        ThemeColor::ToolErrorBg
    } else {
        ThemeColor::ToolSuccessBg
    };
    // The frame's palette generation keys the block's background memo (see
    // [`tool_bg_edges`]); read once so every painted row of this block agrees.
    let generation = Theme::generation();
    let bg = super::tool_bg_edges(state, bg_color, generation);
    let content_width = width.saturating_sub(2).max(1);

    // Outer Container: Spacer(1) (unpainted) + the call Box(1, 1, bg). The
    // call line goes through the same per-block rows memo as the shell path
    // ([`ensure_call_rows`], which needs `&mut state` and so runs BEFORE the
    // `preview` borrow below): the edit formatter is env-dependent, so the
    // text is rendered fresh and the wrapped rows are reused byte-identically
    // while it is unchanged.
    out.push("");
    super::push_painted_blank_row(out, &bg.open, &bg.close, width);
    super::ensure_call_rows(state, expanded, content_width);
    if let Some(cache) = &state.call_rows {
        for visual in &cache.rows {
            super::push_painted_row(out, &bg.open, &bg.close, " ", visual, width);
        }
    }
    let preview = if preview_current {
        state.preview.as_ref()
    } else {
        None
    };
    let preview_error = preview.and_then(|preview| preview.error.as_deref());
    let preview_diff = preview.and_then(|preview| preview.diff.as_deref());
    if let Some(preview) = preview {
        // Spacer(1) + the preview body inside the box. The wrapped, painted
        // rows are memoized ([`EditPreviewRowsCache`]): a steady frame pushes
        // the stored rows, so neither the body nor its wrap is rebuilt.
        super::push_painted_blank_row(out, &bg.open, &bg.close, width);
        let key_hit = state.edit_preview_rows.as_ref().is_some_and(|cache| {
            cache.bg_color == bg_color
                && cache.width == width
                && cache.theme_generation == generation
                && cache.error.as_deref() == preview.error.as_deref()
                && cache.diff.as_deref() == preview.diff.as_deref()
        });
        if !key_hit {
            bump_memo_work!(preview_rebuilds);
            let body = match preview.error.as_deref() {
                Some(error) => with_theme(|theme| theme.fg(ThemeColor::Error, error)),
                None => preview_diff_text(
                    &mut state.preview_diff_text,
                    preview.diff.as_deref().unwrap_or_default(),
                ),
            };
            let mut rows: Vec<String> = Vec::new();
            {
                let mut canvas = Rows::new(&mut rows);
                for visual in wrap_text_with_ansi(&body, content_width) {
                    super::push_painted_row(&mut canvas, &bg.open, &bg.close, " ", &visual, width);
                }
                canvas.trim();
            }
            state.edit_preview_rows = Some(EditPreviewRowsCache {
                error: preview.error.clone(),
                diff: preview.diff.clone(),
                bg_color,
                width,
                theme_generation: generation,
                rows,
            });
        }
        if let Some(cache) = &state.edit_preview_rows {
            for row in &cache.rows {
                out.push(row);
            }
        }
    } else if !state.pending && state.details.is_none() {
        // Legacy replays without stored details/preview keep the
        // args-rebuilt body inside the box (the pre-details behaviour). The
        // body re-parses and re-styles the call's `edits[]` and then wraps it,
        // so both are memoized ([`EditLegacyRowsCache`]) on the builder's
        // inputs.
        let key_hit = state.edit_legacy_rows.as_ref().is_some_and(|cache| {
            cache.is_error == state.is_error
                && cache.bg_color == bg_color
                && cache.width == width
                && cache.theme_generation == generation
                && Arc::ptr_eq(&cache.args, &state.args)
                && Arc::ptr_eq(&cache.output, &state.output)
        });
        if !key_hit {
            bump_memo_work!(legacy_rebuilds);
            let body = super::edit_result_body(&state.args, &state.output, state.is_error);
            let mut rows: Vec<String> = Vec::new();
            if let Some(body) = body {
                let mut canvas = Rows::new(&mut rows);
                for visual in wrap_text_with_ansi(body.trim_start_matches('\n'), content_width) {
                    super::push_painted_row(&mut canvas, &bg.open, &bg.close, " ", &visual, width);
                }
                canvas.trim();
            }
            state.edit_legacy_rows = Some(EditLegacyRowsCache {
                args: Arc::clone(&state.args),
                output: Arc::clone(&state.output),
                is_error: state.is_error,
                bg_color,
                width,
                theme_generation: generation,
                rows,
            });
        }
        if let Some(cache) = &state.edit_legacy_rows {
            for row in &cache.rows {
                out.push(row);
            }
        }
    }
    super::push_painted_blank_row(out, &bg.open, &bg.close, width);

    // Result section below the box (unpainted; upstream result component:
    // Spacer(1) + Text(output, outputPad, 0)). Rebuilding the body renders
    // the whole result diff per frame, so the rows are memoized
    // ([`EditResultRowsCache`]) on the same inputs `edit_result_section`
    // reads.
    if state.details.is_some() {
        let key_hit = state.edit_result_rows.as_ref().is_some_and(|cache| {
            cache.is_error == state.is_error
                && cache.width == width
                && cache.theme_generation == generation
                && Arc::ptr_eq(&cache.output, &state.output)
                && match (&cache.details, &state.details) {
                    (Some(mine), Some(theirs)) => Arc::ptr_eq(mine, theirs),
                    (None, None) => true,
                    _ => false,
                }
                && cache.preview_error.as_deref() == preview_error
                && cache.preview_diff.as_deref() == preview_diff
        });
        if !key_hit {
            bump_memo_work!(edit_result_rebuilds);
            let body = edit_result_section(state, preview_diff, preview_error);
            let mut rows: Vec<String> = Vec::new();
            if let Some(body) = body {
                let mut canvas = Rows::new(&mut rows);
                canvas.push("");
                for visual in wrap_text_with_ansi(&body, content_width) {
                    super::push_prefixed_row(&mut canvas, " ", &visual, width);
                }
                canvas.trim();
            }
            state.edit_result_rows = Some(EditResultRowsCache {
                output: Arc::clone(&state.output),
                details: state.details.clone(),
                is_error: state.is_error,
                preview_error: preview_error.map(str::to_string),
                preview_diff: preview_diff.map(str::to_string),
                width,
                theme_generation: generation,
                rows,
            });
        }
        if let Some(cache) = &state.edit_result_rows {
            for row in &cache.rows {
                out.push(row);
            }
        }
    }
}

// --- Compact read header (renderers/read.ts:22-111) ------------------------
