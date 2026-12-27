//! Editor state, layout cache and paste/undo value types.
//!
//! Extracted from `editor.rs`; the facade re-exports every item so the
//! historical `pir_tui::editor::…` paths keep working.

use super::*;

/// One wrapped layout line: text + cursor position in visible columns.
/// The text borrows the editor state whenever the logical line occupies one
/// layout line; the layout always lives inside the render call that built it,
/// so the common case costs no per-frame `String` copy.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct LayoutLine<'a> {
    pub(crate) text: Cow<'a, str>,
    pub(crate) cursor_pos: Option<usize>,
}

/// Editor state (lines + cursor), matching the upstream `EditorState`.
#[derive(Debug, Clone)]
pub struct EditorState {
    pub lines: Vec<String>,
    pub cursor_line: usize,
    pub cursor_col: usize,
}

impl Default for EditorState {
    fn default() -> Self {
        Self {
            lines: vec![String::new()],
            cursor_line: 0,
            cursor_col: 0,
        }
    }
}

/// What the last editing action was — port of upstream `lastAction`
/// (`editor.ts:352`): consecutive kills accumulate into a single kill-ring
/// entry, yank-pop only fires immediately after a yank, and consecutive
/// word characters coalesce into one undo unit (fish-style).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum LastAction {
    Kill,
    Yank,
    TypeWord,
}

/// Large-paste folding thresholds (upstream `handlePaste`,
/// `editor.ts:1298-1316`): more than 10 lines or more than 1000 characters
/// fold into a `[paste #N …]` marker.
pub(crate) const PASTE_FOLD_MAX_LINES: usize = 10;
pub(crate) const PASTE_FOLD_MAX_CHARS: usize = 1000;

/// Do not retain a submitted prompt larger than this in up-arrow history.
/// The history is a convenience for recalling short prompts; a 50 MB paste
/// (A23-F02) would otherwise stay resident for the whole session in addition
/// to the transcript's own copy.
pub(crate) const MAX_HISTORY_ENTRY_BYTES: usize = 1024 * 1024;

/// Upper bound for the backward scan that locates a paste marker ending at
/// the cursor (`[paste #` + id digits + optional suffix + `]`).
pub(crate) const PASTE_MARKER_MAX_LEN: usize = 64;

/// A registered large paste (upstream `pastes: Map<number, string>` +
/// `pasteCounter`). Inserted text keeps a `[paste #N +L lines]` /
/// `[paste #N C chars]` marker; [`Editor::expanded_text`] and submit
/// expand markers back to the stored content.
#[derive(Debug, Clone, Default)]
pub(crate) struct PasteRegistry {
    /// Folded payloads are shared: an undo snapshot clones the MAP (one
    /// pointer per paste), never the up-to-`MAX_PASTE_BYTES` text, and a
    /// mutating edit pushes one snapshot per word. Cloning the payloads made
    /// a single large paste cost megabytes per keystroke.
    pub(crate) pastes: std::collections::BTreeMap<usize, std::sync::Arc<str>>,
    pub(crate) paste_counter: usize,
}

/// Undo snapshot — port of upstream `EditorSnapshot`
/// (`editor.ts:225-230`): editor text state plus the paste registry, so
/// undo restores folded markers and their ids atomically.
#[derive(Debug, Clone)]
pub(crate) struct EditorSnapshot {
    pub(crate) state: EditorState,
    pub(crate) pastes: std::collections::BTreeMap<usize, std::sync::Arc<str>>,
    pub(crate) paste_counter: usize,
}

/// One wrapped layout chunk with its char range in the logical line
/// (upstream `TextChunk`, `editor.ts:107-111`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct TextChunk {
    pub(crate) start: usize,
    /// Char index one past the chunk end.
    pub(crate) end: usize,
}

/// One entry of the visual-line map (upstream
/// `buildVisualLineMap`, `editor.ts:1836-1861`): a wrapped chunk of one
/// logical line.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct VisualLine {
    pub(crate) logical_line: usize,
    pub(crate) start_col: usize,
    pub(crate) length: usize,
}

/// One cached visual chunk of a logical line. `start_byte`/`end_byte` index
/// the owning `String` so the render path can borrow the slice instead of
/// rebuilding a `String` per wrapped chunk (`start_char`/`end_char` keep the
/// char-indexed cursor math of `wordWrapLine`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct ChunkSpan {
    pub(crate) start_byte: usize,
    pub(crate) end_byte: usize,
    pub(crate) start_char: usize,
    pub(crate) end_char: usize,
}

/// Cached wrap layout for one logical line. Empty `chunks` means the line is
/// empty (one visual row); one chunk means it fits the wrap width.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct LineLayoutPlan {
    pub(crate) chunks: Vec<ChunkSpan>,
}

impl LineLayoutPlan {
    pub(crate) fn visual_count(&self) -> usize {
        self.chunks.len().max(1)
    }
}

/// Incremental wrap-layout cache. `visual_before[i]` is the visual-line index
/// where logical line `i` starts (`visual_before[lines.len()]` is the total),
/// so rendering the visible window is a binary search plus the visible rows —
/// a 10k-line draft costs O(visible) per frame instead of a full re-wrap.
#[derive(Debug, Default)]
pub(crate) struct LayoutCache {
    pub(crate) valid: bool,
    pub(crate) revision: u64,
    pub(crate) width: usize,
    pub(crate) lines: Vec<LineLayoutPlan>,
    pub(crate) visual_before: Vec<usize>,
}

impl LayoutCache {
    pub(crate) fn invalidate(&mut self) {
        self.valid = false;
        self.revision = 0;
        self.width = 0;
        self.lines.clear();
        self.visual_before.clear();
    }

    pub(crate) fn total_visual(&self) -> usize {
        self.visual_before.last().copied().unwrap_or(0)
    }

    pub(crate) fn rebuild(
        &mut self,
        state: &EditorState,
        width: usize,
        valid_ids: &[usize],
        revision: u64,
    ) {
        self.lines = state
            .lines
            .iter()
            .map(|line| build_line_layout(line, width, valid_ids))
            .collect();
        self.width = width;
        self.revision = revision;
        self.valid = true;
        self.rebuild_visual_offsets_from(0);
    }

    pub(crate) fn rebuild_visual_offsets_from(&mut self, from: usize) {
        let base = self.visual_before.get(from).copied().unwrap_or(0);
        self.visual_before.truncate(from);
        self.visual_before.push(base);
        for index in from..self.lines.len() {
            let next = self.visual_before[index] + self.lines[index].visual_count();
            self.visual_before.push(next);
        }
    }

    /// Splice `replacement` over `removed` old logical lines and rebuild only
    /// the shifted tail's visual offsets (the tail plans themselves are
    /// reused verbatim).
    pub(crate) fn replace_lines(
        &mut self,
        start: usize,
        removed: usize,
        replacement: Vec<LineLayoutPlan>,
        revision: u64,
    ) {
        if !self.valid || start + removed > self.lines.len() {
            self.invalidate();
            return;
        }
        self.lines.splice(start..start + removed, replacement);
        self.revision = revision;
        self.rebuild_visual_offsets_from(start);
    }

    pub(crate) fn line_at_visual(&self, visual: usize) -> usize {
        self.visual_before
            .partition_point(|start| *start <= visual)
            .saturating_sub(1)
            .min(self.lines.len().saturating_sub(1))
    }

    pub(crate) fn cursor_visual_index(&self, state: &EditorState) -> usize {
        if self.lines.is_empty() {
            return 0;
        }
        let line_index = state.cursor_line.min(self.lines.len() - 1);
        let base = self.visual_before.get(line_index).copied().unwrap_or(0);
        let plan = &self.lines[line_index];
        if plan.chunks.is_empty() {
            return base;
        }
        let mut chunk_index = plan.chunks.len() - 1;
        for (index, chunk) in plan.chunks.iter().enumerate() {
            let is_last = index + 1 == plan.chunks.len();
            if state.cursor_col >= chunk.start_char
                && (is_last || state.cursor_col < chunk.end_char)
            {
                chunk_index = index;
                break;
            }
        }
        base + chunk_index
    }

    /// Materialize only `[start, end)` visual lines, borrowing the logical
    /// line text from `state`.
    pub(crate) fn visible_layout_lines<'a>(
        &self,
        state: &'a EditorState,
        start: usize,
        end: usize,
    ) -> Vec<LayoutLine<'a>> {
        let end = end.min(self.total_visual());
        let start = start.min(end);
        let mut layout = Vec::with_capacity(end - start);
        for visual in start..end {
            let line_index = self.line_at_visual(visual);
            let line = &state.lines[line_index];
            let column = (line_index == state.cursor_line).then_some(state.cursor_col);
            let plan = &self.lines[line_index];
            if plan.chunks.is_empty() {
                layout.push(LayoutLine {
                    text: Cow::Borrowed(""),
                    cursor_pos: column.map(|_| 0),
                });
                continue;
            }
            let chunk_index = visual - self.visual_before[line_index];
            let chunk = &plan.chunks[chunk_index.min(plan.chunks.len() - 1)];
            let is_last = chunk_index + 1 == plan.chunks.len();
            let cursor_pos = column.and_then(|col| {
                let inside = if is_last {
                    col >= chunk.start_char
                } else {
                    col >= chunk.start_char && col < chunk.end_char
                };
                inside.then(|| (col - chunk.start_char).min(chunk.end_char - chunk.start_char))
            });
            layout.push(LayoutLine {
                text: Cow::Borrowed(&line[chunk.start_byte..chunk.end_byte]),
                cursor_pos,
            });
        }
        layout
    }
}

/// Build the wrap plan for one logical line. Only called when the cache is
/// invalid, the width changed, or the line itself was edited.
pub(crate) fn build_line_layout(line: &str, width: usize, valid_ids: &[usize]) -> LineLayoutPlan {
    if line.is_empty() {
        return LineLayoutPlan::default();
    }
    let content_width = width.max(1);
    if visible_width(line) <= content_width {
        let char_len = line.chars().count();
        return LineLayoutPlan {
            chunks: vec![ChunkSpan {
                start_byte: 0,
                end_byte: line.len(),
                start_char: 0,
                end_char: char_len,
            }],
        };
    }
    let chars: Vec<char> = line.chars().collect();
    let chunks = word_wrap_line(line, content_width, valid_ids);
    let mut byte_offsets: Vec<usize> = line.char_indices().map(|(index, _)| index).collect();
    byte_offsets.push(line.len());
    LineLayoutPlan {
        chunks: chunks
            .into_iter()
            .map(|chunk| {
                let start = chunk.start.min(chars.len());
                let end = chunk.end.min(chars.len());
                ChunkSpan {
                    start_byte: byte_offsets[start],
                    end_byte: byte_offsets[end],
                    start_char: start,
                    end_char: end,
                }
            })
            .collect(),
    }
}

/// Public counter seam for the incremental layout cache (tests / probes).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct LayoutCacheStats {
    pub full_builds: u64,
    pub incremental_updates: u64,
    pub lines_built: u64,
    pub render_passes: u64,
    pub rendered_lines: u64,
    pub cache_hits: u64,
    /// Cursor-motion map served from the warm layout cache.
    pub nav_cache_hits: u64,
    /// Cursor-motion map that had to re-wrap (cache cold or stale).
    pub nav_rebuilds: u64,
}

/// Input-pipeline counters (TUI-P4 burst probes and regression tests).
///
/// `insert_calls` counts [`Editor::insert_text_inner`] invocations — one per
/// typed character before burst coalescing, one per drained run after it.
/// `snapshot_lines` sums the lines cloned by [`Editor::state_snapshot`], the
/// autocomplete path that made the bracketless paste O(draft × chars).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct EditorIoStats {
    pub insert_calls: u64,
    pub insert_chars: u64,
    /// Batch insertions routed through [`Editor::insert_text_burst`].
    pub insert_bursts: u64,
    pub insert_burst_chars: u64,
    pub paste_calls: u64,
    pub paste_bytes: u64,
    pub undo_pushes: u64,
    pub snapshot_calls: u64,
    pub snapshot_lines: u64,
}

/// Public accounting for one `paste_text` call: the input/output sizes plus
/// the bytes actually copied on the paste path (cleaning, registry store and
/// the returned `String`). Tests pin the upper bounds on a 10k-line paste.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct PasteReport {
    pub input_bytes: usize,
    pub output_bytes: usize,
    pub output_chars: usize,
    pub line_count: usize,
    /// 0 = the cleaner borrowed the input unchanged; 1 = one output buffer.
    pub cleaning_allocations: u64,
    pub copied_bytes: usize,
    pub undo_snapshots: u64,
    pub inserted_lines: usize,
}

/// Result of the single-pass paste cleaner. `text` borrows the caller's
/// string when no byte needed rewriting (the common clipboard case).
pub(crate) struct CleanedPaste<'a> {
    pub(crate) text: Cow<'a, str>,
    pub(crate) line_count: usize,
    pub(crate) char_count: usize,
    pub(crate) cleaning_allocations: u64,
    pub(crate) copied_bytes: usize,
}

/// What one insertion copied/added, for the paste accounting.
#[derive(Debug, Clone, Copy, Default)]
pub struct InsertOutcome {
    pub copied_bytes: usize,
    pub lines_added: usize,
}

/// A `!` bash-mode submission parsed from the composer text.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BashSubmission {
    /// Command text with the leading mode `!` removed.
    pub command: String,
    /// `!!` — run without adding the command or output to the model context.
    pub exclude_from_context: bool,
}

/// Parse a composer submission as a bash command.
///
/// `bash_mode` is the editor's explicit mode bit; a `!` prefix alone never
/// selects bash execution (a pasted `!…` is plain text). Inside bash mode the
/// mode `!` is optional — after the first command the editor stays in bash
/// mode with an empty (prefix-free) composer, like a shell prompt. `!!`
/// (one extra `!`) keeps the existing "exclude from context" semantics.
pub fn parse_bash_submission(bash_mode: bool, text: &str) -> Option<BashSubmission> {
    if !bash_mode {
        return None;
    }
    let text = text.trim();
    let command = text.strip_prefix('!').unwrap_or(text);
    let (exclude_from_context, command) = match command.strip_prefix('!') {
        Some(rest) => (true, rest),
        None => (false, command),
    };
    let command = command.trim();
    if command.is_empty() {
        return None;
    }
    Some(BashSubmission {
        command: command.to_string(),
        exclude_from_context,
    })
}

/// A parsed `[paste #N ( +L lines | C chars)?]` / `[image #N]` marker
/// occurrence.
///
/// Both kinds share one grammar and one registry mechanism; only the label
/// differs. `kind` is what the marker renders as and what renumbering must
/// write back.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct PasteMarker {
    pub(crate) id: usize,
    /// Total char length including the brackets.
    pub(crate) len: usize,
    /// The optional suffix between the id digits and `]` (e.g.
    /// ` +5 lines`), preserved verbatim through renumbering.
    pub(crate) suffix: String,
    /// Which label this marker carries (`paste` or `image`).
    pub(crate) kind: MarkerKind,
}

/// The two marker labels the editor folds content into.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum MarkerKind {
    /// `[paste #N +L lines]` — a folded large paste; expands to its text.
    Paste,
    /// `[image #N]` — an attached image; expands to its `@"path"` reference.
    Image,
}

impl MarkerKind {
    /// The literal between `[` and ` #`.
    pub(crate) fn label(self) -> &'static str {
        match self {
            Self::Paste => "paste",
            Self::Image => "image",
        }
    }
}

/// The editor component.
/// pir caps for the editor's session-lifetime structures (upstream keeps
/// both unbounded): generous enough not to affect normal editing, bounded
/// enough to keep a very long session from retaining every snapshot/deletion.
pub(crate) const MAX_UNDO_SNAPSHOTS: usize = 200;
pub(crate) const MAX_KILL_RING_ENTRIES: usize = 64;
pub(crate) const MAX_KILL_RING_BYTES: usize = 256 * 1024;
