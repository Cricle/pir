use super::*;

impl SegmentKey {
    /// Whether this cached entry answers `query` (same segment source, width,
    /// visibility posture, hidden label, mermaid snapshot and theme
    /// generation).
    fn answers(&self, query: &SegmentQuery<'_>) -> bool {
        self.kind == query.kind
            && self.width == query.width
            && self.hidden == query.hidden
            && self.label == query.label
            && self.mermaid == query.mermaid
            && self.theme_generation == query.theme_generation
    }
}

impl SegmentQuery<'_> {
    /// The owned key stored next to the rendered lines.
    fn to_key(&self) -> SegmentKey {
        SegmentKey {
            kind: self.kind,
            width: self.width,
            hidden: self.hidden,
            label: self.label.to_string(),
            mermaid: self.mermaid,
            theme_generation: self.theme_generation,
        }
    }
}

impl AssistantMessageComponent {
    fn next_revision_id() -> u64 {
        NEXT_ASSISTANT_COMPONENT_ID.fetch_add(1, Ordering::Relaxed)
    }

    pub fn new(output_pad: usize) -> Self {
        Self {
            revision_id: Self::next_revision_id(),
            state: Mutex::new(AssistantState {
                message: Arc::new(AssistantMessage::default()),
                hide_thinking: false,
                hidden_label: Arc::new(Mutex::new(None)),
            }),
            cache: Mutex::new(Vec::new()),
            image_rows: Mutex::new(Vec::new()),
            output_pad,
            pad: " ".repeat(output_pad),
        }
    }

    pub fn new_from(
        message: Arc<AssistantMessage>,
        hide_thinking: bool,
        output_pad: usize,
    ) -> Self {
        let message = match super::sanitize_assistant_message(&message) {
            Some(sanitized) => Arc::new(sanitized),
            None => message,
        };
        Self {
            revision_id: Self::next_revision_id(),
            state: Mutex::new(AssistantState {
                message,
                hide_thinking,
                hidden_label: Arc::new(Mutex::new(None)),
            }),
            cache: Mutex::new(Vec::new()),
            image_rows: Mutex::new(Vec::new()),
            output_pad,
            pad: " ".repeat(output_pad),
        }
    }

    /// Share the app's live hidden-thinking label slot (`ChatContainer`'s),
    /// so `ctx.ui.setHiddenThinkingLabel` relabels this component in place.
    pub fn with_hidden_label(self, label: Arc<Mutex<Option<String>>>) -> Self {
        {
            let mut state = self
                .state
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            state.hidden_label = label;
        }
        self
    }

    /// Append body segment `index`'s lines to the canvas: the cached entry's
    /// lines when its key matches, else a fresh render stored for the
    /// following frames. Indexed by render position — the message is
    /// immutable, so a given position always renders the same source
    /// segment; the key guards the width, the visibility posture, the
    /// label, the mermaid snapshot and the theme generation, and the source
    /// text is passed straight to the miss render (never retained).
    fn segment_lines_into(
        &self,
        index: usize,
        query: &SegmentQuery<'_>,
        pad: &str,
        out: &mut Rows<'_>,
    ) {
        if let Some(cached) = self
            .cache
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .get(index)
            .and_then(Option::as_ref)
        {
            if cached.key.answers(query) {
                // A hit copies the cached lines into the pooled rows; the
                // cache keeps its own copy reusable for the next frame (the
                // old `Vec`-returning form deep-cloned every line instead).
                // On a steady frame the pool already holds these exact bytes,
                // so `Rows::push` reuses each pooled row without copying.
                for line in &cached.lines {
                    out.push(line);
                }
                return;
            }
        }

        // Miss: render with the cache lock released (the markdown render
        // reads the global theme; the cache mutex is never held across it).
        let key = query.to_key();
        let lines = render_segment_lines(&key, query.text, self.output_pad, pad);
        for line in &lines {
            out.push(line);
        }
        let mut cache = self
            .cache
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if cache.len() <= index {
            cache.resize_with(index + 1, || None);
        }
        cache[index] = Some(SegmentCache { key, lines });
    }
}

impl Component for AssistantMessageComponent {
    /// A settled assistant message is immutable for the component's life
    /// (`AssistantMessageComponent::new_from` holds one fixed `Arc`), so its
    /// whole rendered row block is cacheable on the frame renderer, exactly
    /// like every other settled block. The old default (`None`) opted the
    /// component out of [`TuiCore::frame_lines`](crate::core::TuiCore)'s
    /// per-component row cache: every steady/dirty frame re-locked the state,
    /// walked the body segments and re-pushed every body row (a 512-message
    /// transcript compared ~10k rows per frame). The remaining render inputs
    /// outside the frame key (width, theme generation) are the live hidden
    /// label (only when `hideThinkingBlock` makes it visible), the
    /// process-wide mermaid mode and the terminal image capability
    /// generation; each is folded into the revision.
    fn content_revision(&self) -> Option<u64> {
        let state = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let mut revision =
            crate::core::mix_content_revision(self.revision_id, u64::from(state.hide_thinking));
        revision = crate::core::mix_content_revision(
            revision,
            crate::markdown::global_mermaid_mode() as u64,
        );
        revision = crate::core::mix_content_revision(
            revision,
            crate::terminal_image::capabilities_generation(),
        );
        if state.hide_thinking {
            // `ctx.ui.setHiddenThinkingLabel` mutates the contents of the
            // shared slot in place, so pointer identity cannot detect it.
            let label = state
                .hidden_label
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let mut label_hash: u64 = 0xcbf2_9ce4_8422_2325;
            for byte in label.as_deref().unwrap_or("Thinking...").bytes() {
                label_hash ^= u64::from(byte);
                label_hash = label_hash.wrapping_mul(0x0000_0100_0000_01B3);
            }
            revision = crate::core::mix_content_revision(revision, label_hash);
        }
        Some(revision)
    }

    /// The trait's owned-line form: the same rows, built through
    /// [`Component::render_into`] in a fresh pool. The frame renderer drives
    /// the canvas path; this bridge keeps `render` correct for any caller
    /// that asks for lines (tests, alternate drivers).
    fn render(&self, width: usize) -> Vec<String> {
        let mut lines = Vec::new();
        {
            let mut rows = Rows::new(&mut lines);
            self.render_into(width, &mut rows);
            rows.trim();
        }
        lines
    }

    /// Direct-write path: every row is written into the frame's recycled row
    /// buffers, so a cached body segment is copied line by line into pooled
    /// rows instead of being deep-cloned into a per-frame line `Vec` — row
    /// for row byte-identical to [`Component::render`].
    fn render_into(&self, width: usize, out: &mut Rows<'_>) {
        let state = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        // The per-segment pad is the component's construction-time invariant
        // (see the `pad` field); the notice branches below read it too.
        let pad = self.pad.as_str();
        // One generation for the whole frame: every segment rendered below is
        // keyed on the palette this frame paints with.
        let generation = Theme::generation();
        // Cache-slot cursor: body segments in render order.
        let mut segment = 0usize;

        // `hideThinkingBlock` plus a whitespace-only live label renders NO
        // thinking row (upstream assistant-message.ts, issue #11402): the old
        // path still emitted the label component, whose theme escapes left a
        // blank row behind. Such a run is invisible for the spacer decision
        // too, so a hidden-thinking-only message before a tool call renders
        // nothing at all.
        let hidden_label_empty = state.hide_thinking && {
            let label = state
                .hidden_label
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            label.as_deref().unwrap_or("Thinking...").trim().is_empty()
        };
        let has_visible_content = state.message.content.iter().any(|block| match block {
            ContentBlock::Text(text) => !text.text.trim().is_empty(),
            ContentBlock::Thinking(thinking) => {
                !thinking.thinking.trim().is_empty() && !hidden_label_empty
            }
            // An image block always occupies at least the fallback line.
            ContentBlock::Image(_) => true,
            _ => false,
        });
        if has_visible_content {
            out.push("");
        }

        let mut thinking_run = 0usize;
        let mut index = 0usize;
        while index < state.message.content.len() {
            match &state.message.content[index] {
                ContentBlock::Text(text) => {
                    if !text.text.trim().is_empty() {
                        // `outputPad` rides the markdown's own paddingX
                        // (upstream `new Markdown(content.text.trim(),
                        // this.outputPad, 0, …)`, assistant-message.ts:114):
                        // every line comes back padded to the full width, so
                        // it must NOT be prefixed again (a width+1 line wraps
                        // in the terminal and desyncs the diff renderer).
                        //
                        // `markdown.mermaid` rides the process-wide snapshot
                        // the TUI host installs at startup (upstream registers
                        // the mermaid transformer on the assistant path); it
                        // is part of the key, so a late mode change re-renders.
                        let query = SegmentQuery {
                            kind: SegmentKind::Text,
                            text: text.text.trim(),
                            width,
                            hidden: false,
                            label: "",
                            mermaid: crate::markdown::global_mermaid_mode(),
                            theme_generation: generation,
                        };
                        self.segment_lines_into(segment, &query, pad, out);
                        segment += 1;
                    }
                    index += 1;
                }
                ContentBlock::Thinking(_) => {
                    // Collect the run of thinking blocks into the
                    // `\n\n`-joined body the markdown below consumes. The
                    // common run is a SINGLE non-empty block — the trimmed
                    // block itself answers the cache key, so a hit frame only
                    // borrows it (the pre-fix form rebuilt the joined copy on
                    // every frame, hit or miss, i.e. re-copied every thinking
                    // body in the transcript per frame); only a multi-block
                    // run materializes the join, exactly the bytes the join
                    // used to produce.
                    let mut joined: Option<String> = None;
                    let mut first_block: Option<&str> = None;
                    while index < state.message.content.len() {
                        if let ContentBlock::Thinking(thinking) = &state.message.content[index] {
                            let trimmed = thinking.thinking.trim();
                            if !trimmed.is_empty() {
                                match (&mut joined, first_block) {
                                    (Some(body), _) => {
                                        body.push_str("\n\n");
                                        body.push_str(trimmed);
                                    }
                                    (None, None) => first_block = Some(trimmed),
                                    (None, Some(first)) => {
                                        let mut body =
                                            String::with_capacity(first.len() + trimmed.len() + 2);
                                        body.push_str(first);
                                        body.push_str("\n\n");
                                        body.push_str(trimmed);
                                        joined = Some(body);
                                    }
                                }
                            }
                            index += 1;
                        } else {
                            break;
                        }
                    }
                    let run = thinking_run;
                    thinking_run += 1;
                    // No non-empty thinking block in the run: nothing to
                    // render (the classic path skipped the run entirely).
                    let Some(blocks) = joined.as_deref().or(first_block) else {
                        let _ = run;
                        continue;
                    };
                    let hidden = state.hide_thinking;
                    // The live label (`setHiddenThinkingLabel`) is BORROWED out
                    // of the shared slot for the key compare: the pre-fix form
                    // cloned it (one `String` per thinking run per frame, plus
                    // a fresh `"Thinking..."` when the slot was empty). The
                    // default is upstream `defaultHiddenThinkingLabel`.
                    let label_guard = state
                        .hidden_label
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner);
                    let label = label_guard.as_deref().unwrap_or("Thinking...");
                    // Hidden posture with no label text: skip the run entirely
                    // so it contributes neither a row nor a spacer (upstream
                    // `hidden && !hiddenThinkingLabel.trim()` continue).
                    if hidden && label.trim().is_empty() {
                        let _ = run;
                        continue;
                    }
                    // Thinking text: outputPad as paddingX like the text
                    // blocks (upstream `new Markdown(thinkingBlocks…,
                    // this.outputPad, 0, …)`); lines are already full-width
                    // padded, so no second prefix. The default options keep
                    // `markdown.mermaid` off on this path (upstream registers
                    // the transformer for the assistant text path only).
                    let query = SegmentQuery {
                        kind: SegmentKind::Thinking,
                        text: blocks,
                        width,
                        hidden,
                        label,
                        mermaid: MermaidRenderingMode::Off,
                        theme_generation: generation,
                    };
                    self.segment_lines_into(segment, &query, pad, out);
                    segment += 1;
                    let has_after =
                        state.message.content[index..]
                            .iter()
                            .any(|block| match block {
                                ContentBlock::Text(text) => !text.text.trim().is_empty(),
                                ContentBlock::Thinking(thinking) => {
                                    !thinking.thinking.trim().is_empty() && !hidden_label_empty
                                }
                                _ => false,
                            });
                    if has_after {
                        out.push("");
                    }
                    let _ = run;
                }
                ContentBlock::Image(image) => {
                    // Inline image block (upstream `components/image.ts`):
                    // Kitty/iTerm2 protocol output when the terminal supports
                    // it, else the upstream `[Image: <mime> <WxH>]` text
                    // line. The reservation width is
                    // `min(width - 2, imageWidthCells-or-60)` like upstream.
                    // The rows are memoized per block ([`AssistantImageRows`]):
                    // an unchanged frame re-pushes them instead of decoding
                    // the payload and re-encoding the protocol lines.
                    let max_width = width.saturating_sub(2).clamp(1, 60);
                    let max_height = max_width.div_ceil(2).max(1);
                    let capabilities_generation = crate::terminal_image::capabilities_generation();
                    let mut image_rows = self
                        .image_rows
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner);
                    if image_rows.len() <= index {
                        image_rows.resize_with(index + 1, || None);
                    }
                    let hit = image_rows[index].as_ref().is_some_and(|entry| {
                        entry.width == width
                            && entry.capabilities_generation == capabilities_generation
                    });
                    if !hit {
                        image_rows[index] = Some(AssistantImageRows {
                            width,
                            capabilities_generation,
                            rows: crate::terminal_image::image_content_lines(
                                &image.data,
                                &image.mime_type,
                                max_width,
                                Some(max_height),
                            ),
                        });
                    }
                    if let Some(entry) = &image_rows[index] {
                        out.push("");
                        for line in &entry.rows {
                            out.push_fmt(format_args!("{pad}{line}"));
                        }
                    }
                    index += 1;
                }
                ContentBlock::ToolCall(_) => {
                    index += 1;
                }
            }
        }

        let has_tool_calls = state
            .message
            .content
            .iter()
            .any(|block| matches!(block, ContentBlock::ToolCall(_)));
        match state.message.stop_reason {
            pir_core::ai::types::StopReason::Length => {
                out.push("");
                out.push_fmt(format_args!(
                    "{pad}{}",
                    with_theme(|theme| theme.fg(
                        ThemeColor::Error,
                        "Response was truncated before completion."
                    ))
                ));
            }
            pir_core::ai::types::StopReason::Aborted if !has_tool_calls => {
                let message = state
                    .message
                    .error_message
                    .as_deref()
                    .filter(|m| *m != "Request was aborted")
                    .unwrap_or("Operation aborted");
                out.push("");
                out.push_fmt(format_args!(
                    "{pad}{}",
                    with_theme(|theme| theme.fg(ThemeColor::Error, message))
                ));
            }
            pir_core::ai::types::StopReason::Error if !has_tool_calls => {
                let message = state
                    .message
                    .error_message
                    .as_deref()
                    .unwrap_or("Unknown error");
                out.push("");
                out.push_fmt(format_args!(
                    "{pad}{}",
                    with_theme(|theme| theme.fg(ThemeColor::Error, &format!("Error: {message}")))
                ));
            }
            _ => {}
        }
    }

    fn invalidate(&self) {
        // The body is immutable once built and the cache key carries every
        // render input, so this is a memory/hygiene reset for the
        // container-driven invalidations (`set_hide_thinking`, label changes,
        // transcript rebuilds) — correctness never depends on it.
        self.cache
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clear();
    }
}

impl ThinkingWork {
    #[doc(hidden)]
    pub fn snapshot() -> Self {
        Self {
            sanitize_calls: THINKING_SANITIZE_CALLS.load(Ordering::Relaxed),
            sanitize_bytes: THINKING_SANITIZE_BYTES.load(Ordering::Relaxed),
        }
    }

    #[doc(hidden)]
    pub fn reset() {
        THINKING_SANITIZE_CALLS.store(0, Ordering::Relaxed);
        THINKING_SANITIZE_BYTES.store(0, Ordering::Relaxed);
    }
}

fn count_thinking_sanitize(input_len: usize) {
    THINKING_SANITIZE_CALLS.fetch_add(1, Ordering::Relaxed);
    THINKING_SANITIZE_BYTES.fetch_add(input_len as u64, Ordering::Relaxed);
}

impl HiddenThinkingRow {
    fn matches(&self, output_pad: usize, theme_generation: u64, label: &str) -> bool {
        self.output_pad == output_pad
            && self.theme_generation == theme_generation
            && self.label == label
    }
}

impl StreamingThinking {
    /// `text` is the raw accumulated thinking body (the live accumulator's
    /// contents); the trimmed body is what renders.
    pub fn new(
        text: &str,
        output_pad: usize,
        hidden: bool,
        label: Arc<Mutex<Option<String>>>,
    ) -> Self {
        let text = sanitize_terminal_text(text);
        Self {
            body: Mutex::new(StreamingRender::new(text.trim().to_string())),
            pending_whitespace: Mutex::new(String::new()),
            output_pad,
            hidden,
            label,
            hidden_row: Mutex::new(None),
        }
    }

    /// Build from an already-shared buffer (the settled-path fixtures): the
    /// trimmed body is copied once into the growing buffer.
    pub fn new_shared(
        text: Arc<str>,
        output_pad: usize,
        hidden: bool,
        label: Arc<Mutex<Option<String>>>,
    ) -> Self {
        Self::new(&text, output_pad, hidden, label)
    }

    /// Replace the accumulated thinking text (a non-append update: the cached
    /// final prefix is dropped).
    pub fn set_text_shared(&self, text: Arc<str>) {
        count_thinking_sanitize(text.len());
        let text = sanitize_terminal_text(&text);
        self.pending_whitespace
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clear();
        self.body
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .replace(text.trim().to_string());
    }

    /// Snapshot update (the fallback path): `text` is the FULL accumulated
    /// thinking body. Only used when the caller cannot prove the appended
    /// delta; it necessarily scans/copies the whole accumulator.
    pub fn set_text_growing(&self, text: &str) {
        // A delta may be only part of an escape sequence; sanitizing each
        // delta still guarantees no ESC ever reaches the terminal (a split
        // sequence's tail renders as inert printable text).
        count_thinking_sanitize(text.len());
        let text = sanitize_terminal_text(text);
        self.pending_whitespace
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clear();
        self.body
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .grow(text.trim());
    }

    /// Live-stream fast path: append only the bytes the accumulator gained
    /// (`appended_text` gives the caller the exact delta from its own copy).
    /// Only this delta is sanitized — the accumulated body is never scanned
    /// again — and trailing whitespace is held until a later delta completes
    /// the line, so the rendered body matches `set_text_growing(full)`.
    pub fn set_text_growing_delta(&self, delta: &str) {
        count_thinking_sanitize(delta.len());
        let delta = sanitize_terminal_text(delta);
        if delta.is_empty() {
            return;
        }
        let mut pending = self
            .pending_whitespace
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let mut body = self
            .body
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let mut combined = String::with_capacity(pending.len() + delta.len());
        if !body.text().is_empty() {
            combined.push_str(&pending);
        }
        pending.clear();
        if body.text().is_empty() {
            combined.push_str(delta.trim_start());
        } else {
            combined.push_str(delta.as_ref());
        }
        let content = combined.trim_end();
        if !content.is_empty() {
            body.grow_delta(content);
        }
        pending.push_str(&combined[content.len()..]);
    }
}

impl Component for StreamingThinking {
    /// The trait's owned-line form: the same rows, built through
    /// [`Component::render_into`] in a fresh pool. The frame renderer drives
    /// the canvas path; this bridge keeps `render` correct for callers that
    /// ask for lines (tests, alternate drivers).
    fn render(&self, width: usize) -> Vec<String> {
        let mut lines = Vec::new();
        {
            let mut rows = Rows::new(&mut lines);
            self.render_into(width, &mut rows);
            rows.trim();
        }
        lines
    }

    /// Direct-write path: the visible body goes through the shared incremental
    /// renderer's canvas form (its cached prefix/tail rows are pushed into the
    /// frame's recycled buffers, so an unchanged body allocates no row), and
    /// the hidden posture re-pushes its memoized `{pad}{label}` row. Row for
    /// row byte-identical to [`Component::render`].
    fn render_into(&self, width: usize, out: &mut Rows<'_>) {
        if self.hidden {
            // `settings.hideThinkingBlock`: the single `{pad}{label}` line,
            // italic in `ThinkingText` — the exact line the settled component
            // renders for a hidden run. The row is memoized (see
            // [`HiddenThinkingRow`]): it only moves when the label slot, the
            // output padding or the palette does, so a steady-state frame
            // re-pushes the stored row — copied into the frame's recycled
            // buffer, never moved out of the memo.
            let mut memo = self
                .hidden_row
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let label = self
                .label
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            // The live label (upstream `hiddenThinkingLabel`), the default
            // ("Thinking...", upstream `defaultHiddenThinkingLabel`) otherwise.
            let label_text = label.as_deref().unwrap_or("Thinking...");
            // A whitespace-only label renders no row at all (upstream
            // assistant-message.ts, issue #11402): without this the hidden
            // posture painted an escape-only blank row.
            if label_text.trim().is_empty() {
                return;
            }
            // One palette generation per render, like the tool-result memo: a
            // generation that moved mid-render misses on the next frame.
            let generation = Theme::generation();
            let fresh = !memo
                .as_ref()
                .is_some_and(|entry| entry.matches(self.output_pad, generation, label_text));
            if fresh {
                let painted = with_theme(|theme| {
                    theme.italic(&theme.fg(ThemeColor::ThinkingText, label_text))
                });
                let mut row = String::with_capacity(self.output_pad + painted.len());
                for _ in 0..self.output_pad {
                    row.push(' ');
                }
                row.push_str(&painted);
                *memo = Some(HiddenThinkingRow {
                    row,
                    label: label_text.to_string(),
                    output_pad: self.output_pad,
                    theme_generation: generation,
                });
            }
            if let Some(entry) = memo.as_ref() {
                out.push(&entry.row);
            }
            return;
        }
        // Visible thinking: the trimmed body through the assistant thinking
        // markdown (defaults), every line painted in `ThinkingText` — the same
        // arguments `render_segment_lines` passes for a visible thinking run.
        let painter = |line: &str| with_theme(|theme| theme.fg(ThemeColor::ThinkingText, line));
        let painter: &dyn Fn(&str) -> String = &painter;
        self.body
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .lines_into(
                RenderCtx {
                    width,
                    padding_x: self.output_pad,
                    padding_y: 0,
                    theme: &MarkdownTheme::default(),
                    options: &MarkdownOptions::default(),
                    paint: Some(painter),
                },
                out,
            );
    }

    fn invalidate(&self) {
        self.body
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .invalidate();
        *self
            .hidden_row
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = None;
    }
}

/// Materialize one body segment's final lines — the cache-miss path, kept
/// byte-identical to what the component emitted before it cached: text
/// blocks render through the assistant markdown options; thinking runs
/// through the defaults, painted in `ThinkingText`; a hidden run is the
/// single `{pad}{label}` line.
fn render_segment_lines(key: &SegmentKey, text: &str, output_pad: usize, pad: &str) -> Vec<String> {
    match key.kind {
        SegmentKind::Text => render_padded_lines(
            text,
            key.width,
            output_pad,
            0,
            &MarkdownTheme::default(),
            &MarkdownOptions {
                mermaid: key.mermaid,
                ..MarkdownOptions::default()
            },
        ),
        SegmentKind::Thinking if key.hidden => vec![with_theme(|theme| {
            format!(
                "{pad}{}",
                theme.italic(&theme.fg(ThemeColor::ThinkingText, &key.label))
            )
        })],
        SegmentKind::Thinking => render_padded_lines(
            text,
            key.width,
            output_pad,
            0,
            &MarkdownTheme::default(),
            &MarkdownOptions::default(),
        )
        .into_iter()
        .map(|line| with_theme(|theme| theme.fg(ThemeColor::ThinkingText, &line)))
        .collect(),
    }
}
