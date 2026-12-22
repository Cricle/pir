use super::*;

impl ResultRowsKey {
    fn matches(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.output, &other.output)
            && match (&self.details, &other.details) {
                (Some(mine), Some(theirs)) => Arc::ptr_eq(mine, theirs),
                (None, None) => true,
                _ => false,
            }
            && self.expanded == other.expanded
            && self.width == other.width
            && self.theme_generation == other.theme_generation
            && self.pending == other.pending
            && self.is_error == other.is_error
            && self.duration_ms == other.duration_ms
    }
}

impl ResultRenderer {
    fn of(tool_name: &str) -> Self {
        match tool_name {
            "bash" | "powershell" => Self::Shell,
            "read" => Self::Read,
            "write" => Self::Write,
            "grep" => Self::Grep,
            "find" => Self::Find,
            "ls" => Self::Ls,
            "subagent" => Self::Subagent,
            _ => Self::Other,
        }
    }
}

impl PartialEq for ResultSharedKey {
    fn eq(&self, other: &Self) -> bool {
        self.renderer == other.renderer
            && Arc::ptr_eq(&self.output, &other.output)
            && Arc::ptr_eq(&self.args, &other.args)
            && match (&self.details, &other.details) {
                (Some(mine), Some(theirs)) => Arc::ptr_eq(mine, theirs),
                (None, None) => true,
                _ => false,
            }
            && self.expanded == other.expanded
            && self.width == other.width
            && self.theme_generation == other.theme_generation
            && self.pending == other.pending
            && self.is_error == other.is_error
            && self.duration_ms == other.duration_ms
    }
}

impl Eq for ResultSharedKey {}

impl std::hash::Hash for ResultSharedKey {
    fn hash<H: std::hash::Hasher>(&self, state: &mut H) {
        self.renderer.hash(state);
        (str::as_ptr(&self.output) as usize).hash(state);
        (Arc::as_ptr(&self.args) as usize).hash(state);
        self.details
            .as_ref()
            .map_or(0usize, |details| Arc::as_ptr(details) as usize)
            .hash(state);
        self.expanded.hash(state);
        self.width.hash(state);
        self.theme_generation.hash(state);
        self.pending.hash(state);
        self.is_error.hash(state);
        self.duration_ms.hash(state);
    }
}

/// The shared memo's rendered rows for `key`, when the same entry revision
/// was already rendered at the same width/posture/palette.
fn shared_result_rows(key: &ResultSharedKey) -> Option<Arc<Vec<String>>> {
    let memo = RESULT_SHARED_MEMO.get_or_init(|| Mutex::new(ResultSharedMemo::default()));
    let guard = memo
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    guard.map.get(key).cloned()
}

/// Publish freshly rendered result-section rows for `key`, evicting the
/// oldest entries while either bound is exceeded.
fn store_shared_result_rows(key: ResultSharedKey, rows: Arc<Vec<String>>) {
    let memo = RESULT_SHARED_MEMO.get_or_init(|| Mutex::new(ResultSharedMemo::default()));
    let mut guard = memo
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    if guard.map.contains_key(&key) {
        return;
    }
    guard.payload_bytes = guard.payload_bytes.saturating_add(key.output.len());
    guard.order.push_back(key.clone());
    guard.map.insert(key, rows);
    while (guard.map.len() > RESULT_SHARED_MEMO_MAX_ENTRIES
        || guard.payload_bytes > RESULT_SHARED_MEMO_MAX_PAYLOAD_BYTES)
        && guard.order.len() > 1
    {
        if let Some(evicted) = guard.order.pop_front() {
            if guard.map.remove(&evicted).is_some() {
                guard.payload_bytes = guard.payload_bytes.saturating_sub(evicted.output.len());
            }
        }
    }
}

impl ToolMemoWork {
    /// The process-wide counters as of now (tests / probes).
    #[doc(hidden)]
    pub fn snapshot() -> Self {
        Self {
            frames: TOOL_MEMO_WORK.frames.load(Ordering::Relaxed),
            call_text_formats: TOOL_MEMO_WORK.call_text_formats.load(Ordering::Relaxed),
            call_rows_rewraps: TOOL_MEMO_WORK.call_rows_rewraps.load(Ordering::Relaxed),
            call_rows_rebuilds: TOOL_MEMO_WORK.call_rows_rebuilds.load(Ordering::Relaxed),
            bg_rebuilds: TOOL_MEMO_WORK.bg_rebuilds.load(Ordering::Relaxed),
            tail_rebuilds: TOOL_MEMO_WORK.tail_rebuilds.load(Ordering::Relaxed),
            result_rebuilds: TOOL_MEMO_WORK.result_rebuilds.load(Ordering::Relaxed),
            result_shared_hits: TOOL_MEMO_WORK.result_shared_hits.load(Ordering::Relaxed),
            preview_rebuilds: TOOL_MEMO_WORK.preview_rebuilds.load(Ordering::Relaxed),
            legacy_rebuilds: TOOL_MEMO_WORK.legacy_rebuilds.load(Ordering::Relaxed),
            edit_result_rebuilds: TOOL_MEMO_WORK.edit_result_rebuilds.load(Ordering::Relaxed),
            user_bash_rebuilds: TOOL_MEMO_WORK.user_bash_rebuilds.load(Ordering::Relaxed),
        }
    }

    /// Zero every counter (tests read a per-frame delta around a render).
    #[doc(hidden)]
    pub fn reset() {
        for counter in [
            &TOOL_MEMO_WORK.frames,
            &TOOL_MEMO_WORK.call_text_formats,
            &TOOL_MEMO_WORK.call_rows_rewraps,
            &TOOL_MEMO_WORK.call_rows_rebuilds,
            &TOOL_MEMO_WORK.bg_rebuilds,
            &TOOL_MEMO_WORK.tail_rebuilds,
            &TOOL_MEMO_WORK.result_rebuilds,
            &TOOL_MEMO_WORK.result_shared_hits,
            &TOOL_MEMO_WORK.preview_rebuilds,
            &TOOL_MEMO_WORK.legacy_rebuilds,
            &TOOL_MEMO_WORK.edit_result_rebuilds,
            &TOOL_MEMO_WORK.user_bash_rebuilds,
        ] {
            counter.store(0, Ordering::Relaxed);
        }
    }
}

/// The transcript rows of a tool result's image blocks, in the upstream
/// `ToolExecutionComponent` shape: one unpainted spacer, then the block's
/// protocol lines (or its `[Image: …]` fallback) at the shared transcript
/// image width (`min(width - 2, imageWidthCells-or-60)`, like the assistant
/// image arm and upstream `components/image.ts`).
pub fn tool_image_lines(images: &[ImageContent], width: usize) -> Vec<String> {
    if images.is_empty() {
        return Vec::new();
    }
    let max_width = width.saturating_sub(2).clamp(1, 60);
    let max_height = max_width.div_ceil(2).max(1);
    let mut rows = Vec::new();
    for image in images {
        rows.push(String::new());
        rows.extend(crate::terminal_image::image_content_lines(
            &image.data,
            &image.mime_type,
            max_width,
            Some(max_height),
        ));
    }
    rows
}

impl ToolExecutionComponent {
    pub fn new(
        tool_name: &str,
        args: Arc<serde_json::Value>,
        tools_expanded: Arc<AtomicBool>,
    ) -> Self {
        // Tool-call arguments are model output and are printed by the call
        // formatters (bash command, paths, edit bodies): sanitize the strings
        // before any of them sees the value. The real tool invocation uses the
        // original args; this component only renders. When sanitizing replaced
        // a deep tree (depth cap), release the original owner iteratively — a
        // recursive `Value::drop` here would overflow the render thread.
        let args = match super::sanitize_json_value(&args) {
            Some(sanitized) => {
                super::drop_json_arc(args);
                Arc::new(sanitized)
            }
            None => args,
        };
        Self {
            state: Mutex::new(ToolState {
                tool_name: tool_name.to_string(),
                args,
                output: Arc::from(""),
                is_error: false,
                blocked: false,
                duration_ms: None,
                pending: true,
                details: None,
                started_at: None,
                preview: None,
                call_rows: None,
                write_preview: None,
                preview_key: None,
                preview_diff_text: None,
                result_rows: None,
                bg_edges: None,
                timer_tail: None,
                user_bash_rows: None,
                edit_preview_rows: None,
                edit_legacy_rows: None,
                edit_result_rows: None,
                images: Arc::new(Vec::new()),
                image_rows: None,
            }),
            tools_expanded,
        }
    }

    /// Attach the result metadata the entry carries (details / start time /
    /// edit preview); called once per rebuild from the chat entry.
    pub fn set_meta(
        &self,
        details: Option<Arc<serde_json::Value>>,
        started_at: Option<std::time::Instant>,
        preview: Option<crate::app::ToolPreview>,
    ) {
        let mut state = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        // Result details carry `diff`/`fullOutputPath` and other strings that
        // result renderers print verbatim; sanitize them with the same policy.
        let details = details.map(|details| match super::sanitize_json_value(&details) {
            Some(sanitized) => {
                super::drop_json_arc(details);
                Arc::new(sanitized)
            }
            None => details,
        });
        let preview = preview.map(|preview| crate::app::ToolPreview {
            args_key: super::sanitize_owned(&preview.args_key).unwrap_or(preview.args_key),
            diff: preview
                .diff
                .map(|diff| super::sanitize_owned(&diff).unwrap_or(diff)),
            first_changed_line: preview.first_changed_line,
            error: preview
                .error
                .map(|error| super::sanitize_owned(&error).unwrap_or(error)),
        });
        state.details = details;
        state.started_at = started_at;
        state.preview = preview;
    }

    /// Apply a streamed partial-output snapshot (`tool_execution_update` with
    /// `isPartial`): the rolling output updates while the block STAYS pending
    /// — upstream's `updateDisplay` streamed result. [`Self::update_result`]
    /// is the settle path and unconditionally clears `pending`, so a pending
    /// block (which still renders its result section: the shell path paints
    /// the live tail) must take partials through this setter instead.
    pub fn set_output(&self, output: Arc<str>) {
        // Tool stdout/stderr is untrusted (commands, MCP responses, file
        // contents) and is painted line-by-line by every result renderer.
        // Sanitize once here; clean output keeps its original `Arc`.
        let output = match super::sanitize_owned(&output) {
            Some(sanitized) => Arc::<str>::from(sanitized),
            None => output,
        };
        let mut state = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        state.output = output;
    }

    /// Upstream `updateResult`: the block leaves the pending phase; the
    /// background flips to success/error and the duration is recorded.
    pub fn update_result(&self, output: Arc<str>, is_error: bool, duration_ms: Option<u64>) {
        self.update_result_with_phase(output, is_error, false, duration_ms);
    }

    /// [`Self::update_result`] with the gate-blocked flag: a blocked call
    /// renders on the amber `toolBlockedBg` (awaiting a decision), not as an
    /// error.
    pub fn update_result_with_phase(
        &self,
        output: Arc<str>,
        is_error: bool,
        blocked: bool,
        duration_ms: Option<u64>,
    ) {
        // Tool stdout/stderr is untrusted (commands, MCP responses, file
        // contents) and is painted line-by-line by every result renderer.
        // Sanitize once here; clean output keeps its original `Arc`.
        let output = match super::sanitize_owned(&output) {
            Some(sanitized) => Arc::<str>::from(sanitized),
            None => output,
        };
        let mut state = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        state.output = output;
        state.is_error = is_error;
        state.blocked = blocked;
        state.duration_ms = duration_ms;
        state.pending = false;
    }

    /// Attach the result's image content blocks (upstream
    /// `ToolExecutionComponent.updateDisplay`'s `imageBlocks`). Called by the
    /// entry rebuild/patch paths; an empty vector is a no-op that clears the
    /// cached rows.
    pub fn set_images(&self, images: Arc<Vec<ImageContent>>) {
        let mut state = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let unchanged = Arc::ptr_eq(&state.images, &images);
        if !unchanged {
            state.images = images;
            state.image_rows = None;
        }
    }

    fn phase(&self, state: &ToolState) -> ToolPhase {
        if state.pending {
            ToolPhase::Pending
        } else if state.blocked {
            ToolPhase::Blocked
        } else if state.is_error {
            ToolPhase::Error
        } else {
            ToolPhase::Success
        }
    }

    fn bg_color(phase: ToolPhase) -> ThemeColor {
        match phase {
            ToolPhase::Pending => ThemeColor::ToolPendingBg,
            ToolPhase::Success => ThemeColor::ToolSuccessBg,
            ToolPhase::Error => ThemeColor::ToolErrorBg,
            ToolPhase::Blocked => ThemeColor::ToolBlockedBg,
        }
    }
}

impl Component for ToolExecutionComponent {
    /// The trait's owned-line form: the same rows, built through
    /// [`ToolExecutionComponent::render_into`] in a fresh pool. The frame
    /// renderer drives the canvas path; this bridge keeps `render` correct
    /// for any caller that asks for lines (tests, alternate drivers).
    fn render(&self, width: usize) -> Vec<String> {
        let mut lines = Vec::new();
        {
            let mut rows = Rows::new(&mut lines);
            self.render_into(width, &mut rows);
            rows.trim();
        }
        lines
    }

    /// Canvas-direct render: every box/spacer row is written into the frame's
    /// recycled row buffers and padded/painted IN PLACE. The old `render`
    /// path allocated, per frame, the block's line `Vec` plus one padded
    /// `String` per row, and the frame renderer then copied each of those
    /// into a canvas row and dropped it. Rows stay byte-identical (same
    /// order, same padding, same background escapes).
    fn render_into(&self, width: usize, out: &mut Rows<'_>) {
        let expanded = self.tools_expanded.load(Ordering::SeqCst);
        let mut state = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        // `!`/`!!` bash renders as its dedicated block (a separate upstream
        // component; never the tool-box shell).
        bump_memo_work!(frames);
        if super::is_user_bash(&state.tool_name, &state.args) {
            super::render_user_bash(&mut state, width, expanded, out);
            return;
        }
        // The edit tool renders its own shell (`renderShell: "self"`).
        if state.tool_name == "edit" {
            super::render_edit_block(&mut state, width, expanded, out);
            // Upstream appends the result's image components after the
            // component's own content (`ToolExecutionComponent.updateDisplay`
            // adds them outside the content box).
            render_tool_images(&mut state, width, out);
            return;
        }
        let bg_color = Self::bg_color(self.phase(&state));
        // One palette generation for the whole block: the background pair and
        // the memoized result rows are keyed on the theme this frame paints
        // with, so a mid-render swap repaints on the next frame instead of
        // reusing a mixed-palette entry.
        let generation = Theme::generation();
        let bg = super::tool_bg_edges(&mut state, bg_color, generation);
        // Box content width (Box.render → Math.max(1, width - paddingX * 2),
        // box.ts:105) — children wrap to this; each rendered line is then
        // re-padded to the full width and background-painted.
        let content_width = width.saturating_sub(2).max(1);

        // Upstream Container: Spacer(1) (unpainted) + Box(1, 1, bg)
        // (tool-execution.ts:85-99).
        out.push("");
        // Box top padding: applyBg("", width).
        super::push_painted_blank_row(out, &bg.open, &bg.close, width);
        // Call line (upstream `renderCall`/`createCallFallback`): wrapped by
        // the Text component to the box content width. The rows are memoized
        // per block ([`ensure_call_rows`]): an unchanged frame re-pushes them
        // instead of re-formatting and re-wrapping the line.
        super::ensure_call_rows(&mut state, expanded, content_width);
        if let Some(cache) = &state.call_rows {
            for visual in &cache.rows {
                super::push_painted_row(out, &bg.open, &bg.close, " ", visual, width);
            }
        }

        let is_shell = state.tool_name == "bash" || state.tool_name == "powershell";
        // The codemode row shows the elapsed/total time like bash rows
        // (upstream `renderers/codemode.ts` + `toolTimerText`/`startToolTimer`
        // in render-utils.ts, #10708).
        let is_timed = is_shell || state.tool_name == "codemode";
        // The result section renders when the run settled; shell tools render
        // live partial output snapshots while pending (upstream
        // `tool_execution_update` with `isPartial: true`), and a codemode row
        // shows its live `Elapsed` tail while the script runs.
        //
        // The whole section is memoized (see [`ResultRowsCache`]): it is the
        // frame's most expensive piece by far — the shell branch styles AND
        // wraps the WHOLE result body every time it runs (a per-line
        // `format!` plus grapheme-width measurement of the wrapped copy), and
        // the read/grep/find/ls/fallback branches re-scan the whole output —
        // so a frame whose block did not change now pushes the stored rows
        // instead of re-rendering them. A settled block is a guaranteed hit
        // until the theme/width/expansion changes; a pending shell block
        // misses while its output grows, exactly when re-rendering is
        // required anyway. The timer tail is not part of the key: it is a
        // single row painted after the cached section, so the 0.1 s display
        // tick never re-renders the body.
        let key = ResultRowsKey {
            output: Arc::clone(&state.output),
            details: state.details.clone(),
            expanded,
            width,
            theme_generation: generation,
            pending: state.pending,
            is_error: state.is_error,
            duration_ms: state.duration_ms,
        };
        if !state
            .result_rows
            .as_ref()
            .is_some_and(|cache| cache.key.matches(&key))
        {
            // A rebuilt component still finds the rows this entry revision
            // already rendered (another container/frame/component gave the
            // same key); the exact rows a cold render would produce are what
            // the shared memo stores (see [`ResultSharedMemo`]).
            let shared_key = ResultSharedKey {
                renderer: ResultRenderer::of(&state.tool_name),
                output: Arc::clone(&state.output),
                details: state.details.clone(),
                args: Arc::clone(&state.args),
                expanded,
                width,
                theme_generation: generation,
                pending: state.pending,
                is_error: state.is_error,
                duration_ms: state.duration_ms,
            };
            if let Some(rows) = shared_result_rows(&shared_key) {
                bump_memo_work!(result_shared_hits);
                state.result_rows = Some(ResultRowsCache { key, rows });
            } else {
                bump_memo_work!(result_rebuilds);
                let mut rows: Vec<String> = Vec::new();
                {
                    let mut canvas = Rows::new(&mut rows);
                    super::render_result_section(
                        &state,
                        &ResultSectionCtx {
                            is_shell,
                            is_timed,
                            expanded,
                            width,
                            bg_open: &bg.open,
                            bg_close: &bg.close,
                        },
                        &mut canvas,
                    );
                    canvas.trim();
                }
                let rows = Arc::new(rows);
                store_shared_result_rows(shared_key, Arc::clone(&rows));
                state.result_rows = Some(ResultRowsCache { key, rows });
            }
        }
        if let Some(cache) = &state.result_rows {
            for row in cache.rows.iter() {
                out.push(row);
            }
        }

        // The timer row (renderers/bash.ts:104-110; renderer.ts:147-151 for
        // codemode): painted from the memoized text every frame. This is the
        // only work a 0.1 s clock tick causes — a blank spacer, one styled
        // string and its wrap — instead of the whole cached body above.
        if is_shell || state.tool_name == "codemode" {
            if let Some(tail) = super::cached_timer_tail(&mut state) {
                let tail = with_theme(|theme| theme.fg(ThemeColor::Muted, tail.as_ref()));
                super::push_painted_blank_row(out, &bg.open, &bg.close, width);
                for line in wrap_text_with_ansi(&tail, content_width) {
                    super::push_painted_row(out, &bg.open, &bg.close, " ", &line, width);
                }
            }
        }

        // Box bottom padding.
        super::push_painted_blank_row(out, &bg.open, &bg.close, width);
        render_tool_images(&mut state, width, out);
    }

    fn invalidate(&self) {}
}
/// Write the block's result-image rows into the canvas (the upstream
/// `imageSpacers`/`Image` children appended after the content box). Rows are
/// memoized on the image `Arc` identity, the render width and the terminal
/// capability generation, so a steady frame re-pushes them instead of
/// re-encoding (and possibly re-transcoding) every image payload.
fn render_tool_images(state: &mut ToolState, width: usize, out: &mut Rows<'_>) {
    if state.images.is_empty() {
        state.image_rows = None;
        return;
    }
    let capabilities_generation = crate::terminal_image::capabilities_generation();
    let hit = state.image_rows.as_ref().is_some_and(|cache| {
        Arc::ptr_eq(&cache.images, &state.images)
            && cache.width == width
            && cache.capabilities_generation == capabilities_generation
    });
    if !hit {
        let rows = tool_image_lines(&state.images, width);
        state.image_rows = Some(ImageRowsCache {
            images: Arc::clone(&state.images),
            width,
            capabilities_generation,
            rows,
        });
    }
    if let Some(cache) = &state.image_rows {
        for row in &cache.rows {
            out.push(row);
        }
    }
}
