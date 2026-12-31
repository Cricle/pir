//! Chat message components — port of upstream `user-message.ts`,
//! `assistant-message.ts`, and `tool-execution.ts` rendering.
//!
//! Contracts pinned from the TypeScript:
//! - user messages: markdown in a `userMessageBg` block, 1-cell side
//!   padding, **no "You" label**;
//! - assistant messages: spacer + trimmed markdown per text block; thinking
//!   blocks render dim-italic (or the `Thinking...` label when hidden);
//!   error/abort/length tails render in the error color;
//! - tool executions: a `toolPendingBg` block while running that flips to
//!   `toolSuccessBg`/`toolErrorBg` when done; per-tool call formatters
//!   match upstream (`$ cmd`, `read path`, `edit path`, `grep /pat/`, …).
//!
//! # Row caches and their budget
//!
//! Every block type here memoizes the rows it last built (`SegmentCache`,
//! `ResultRowsCache`/`CallRowsCache`/`UserBashRowsCache`/`Edit*RowsCache`,
//! `TextRowsCache`, the markdown caches), each keyed by the render inputs it
//! depends on — the per-frame allocation ceilings in
//! `tests/tui_frame_reuse.rs` are what those memos buy. The caches are
//! owned by the COMPONENT, so their memory lifetime is the component's: a
//! block that leaves the transcript window is dropped by
//! `ChatContainer::set_entries` (the windowed slice) and takes its rows with
//! it. The block-level cap therefore lives with the window that decides
//! which components exist — [`crate::terminal::TranscriptWindow`] and
//! its `TRANSCRIPT_TAIL_BYTES` / `TRANSCRIPT_WINDOW_MAX_BYTES` /
//! `TRANSCRIPT_WINDOW_MAX_ENTRIES` budgets — rather than in a per-component
//! LRU here: a long session's resident rows are bounded by the window, and
//! the components inside it keep the memo guarantees above. Inside a long
//! materialized band the per-entry row caches are additionally bounded behind
//! the live tail by `ChatBlockCache::release_rendered_caches_behind_tail`
//! (`terminal::BLOCK_RENDER_CACHE_TAIL_ENTRIES`): the components there are
//! rebuilt from the same entries, so the rows are a cache miss, never a
//! different render (PIR-TUI-028).

// Pre-existing baseline lints (tui is frozen for the parity batch).
#![allow(clippy::field_reassign_with_default)]
#![allow(clippy::collapsible_match)]

use std::borrow::Cow;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock, RwLock};

/// One relaxed increment on a [`ToolMemoWork`] counter.
macro_rules! bump_memo_work {
    ($field:ident) => {
        TOOL_MEMO_WORK.$field.fetch_add(1, Ordering::Relaxed)
    };
}

use super::ansi::{visible_width, wrap_text_with_ansi, BG_RESET};
use super::core::{Component, Rows, Text};
use super::markdown::{
    render_padded_lines, Markdown, MarkdownOptions, MarkdownTheme, RenderCtx, StreamingRender,
};
use super::syntax;
use super::theme::{with_theme, Theme, ThemeColor};
use pir_core::ai::types::{AssistantMessage, ContentBlock, ImageContent};
use pir_core::coding_agent::truncate::{format_size, DEFAULT_MAX_BYTES, DEFAULT_MAX_LINES};
use pir_core::config::settings::MermaidRenderingMode;
use pir_core::text::sanitize_terminal_text;

/// Deepest JSON level the TUI render formatters walk. Tool arguments and
/// result details are model/MCP-controlled: a deeply nested array/object
/// (or a `serde_json` value built by a tool) would otherwise recurse once
/// per level in [`sanitize_json_value`], the JSON preview formatters and the
/// render-digest hasher until the worker/UI stack is exhausted. Past this
/// level the value is replaced with a visible marker; execution always uses
/// the original JSON, this cap is render-only.
pub(crate) const MAX_JSON_RENDER_DEPTH: usize = 64;

/// Visible stand-in inserted when a render walks past
/// [`MAX_JSON_RENDER_DEPTH`]. Never silently drops the subtree: the tool card
/// shows that output was elided instead of pretending it was empty.
const JSON_DEPTH_ELISION: &str = "[... nested JSON truncated for display ...]";

/// User message component (upstream `UserMessageComponent`): markdown
/// inside a padded background box. Deliberately renders **no "You:"**
/// prefix — the background block is the only affordance.
pub struct UserMessageComponent {
    boxed: BoxContainer,
    /// Memo of this message's final painted rows (see
    /// [`UserMessageRowsCache`]).
    cache: Mutex<Option<UserMessageRowsCache>>,
}

/// Memo of one user message's painted rows.
///
/// The message text is fixed at construction (`UserMessageComponent::new`;
/// there is no setter), so the box's body and its background painter are a
/// pure function of the render width and the active palette. Without the memo
/// the box repaints every row on every frame (its painter is a closure, so
/// `BoxContainer` itself cannot key it) — the last non-zero steady-frame
/// component of a user turn, i.e. one `String` allocation per row per frame
/// for as long as the message is on screen.
struct UserMessageRowsCache {
    width: usize,
    theme_generation: u64,
    rows: Vec<String>,
}

use super::core::BoxContainer;

/// Above this many input bytes a user message is rendered as plain text and
/// only its head is wrapped; the full payload still goes to the model and the
/// session. A 50 MB pasted message otherwise turns into a Markdown document
/// plus one row allocation per line (A23-F02: ~0.8 GB retained, ~1.7 GB peak).
const USER_MESSAGE_PLAIN_RENDER_BYTES: usize = 32 * 1024;
/// Characters actually painted/retained for a huge message. The terminal
/// window shows at most a few thousand characters; keeping 128 K leaves ample
/// context while bounding the rows/allocations for a 50 MB paste.
const USER_MESSAGE_DISPLAY_MAX_CHARS: usize = 128 * 1024;

/// Plain wrapped text for a pathological user paste.
///
/// The Markdown inline parser is superlinear on a multi-kilobyte line with
/// no newline, and a huge multi-line paste expands into hundreds of thousands
/// of parsed spans/rows. The box only needs visible rows, so render plain text
/// directly and cap the painted prefix; the message itself is never truncated
/// (submit uses the editor's full text, not this component).
struct PlainUserText {
    /// The painted text: the full input for normal messages, or the bounded
    /// head + omission notice for a huge one. The component is display-only,
    /// so retaining the untouched 50 MB payload here would be dead weight.
    text: String,
}

/// A parsed `<skill …>` user-message block (upstream `ParsedSkillBlock`,
/// agent-session.ts:166-186).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ParsedSkillBlock {
    pub name: String,
    pub location: String,
    /// The skill file body between the opening and closing tags (upstream
    /// `match[3]`, untrimmed).
    pub content: String,
    /// The user text after the block (`\n\n`-separated and trimmed, upstream
    /// `match[4]?.trim() || undefined`); `None` when the block is the whole
    /// message.
    pub user_message: Option<String>,
}

/// The `[skill]` invocation card (upstream
/// `SkillInvocationMessageComponent`, components/skill-invocation-message.ts):
/// a `customMessageBg` box that collapses to one
/// `[skill] <name> (ctrl+o to expand)` line and expands with Ctrl+O
/// (`app.tools.expand`, shared with the tool blocks) to the `[skill]` label
/// plus the skill body as markdown.
pub struct SkillInvocationComponent {
    tools_expanded: Arc<AtomicBool>,
    collapsed: BoxContainer,
    expanded: BoxContainer,
}

/// Assistant message component (upstream `AssistantMessageComponent`).
pub struct AssistantMessageComponent {
    /// Process-unique identity of this immutable message view. The frame
    /// renderer caches the component's whole rendered row block keyed on
    /// [`Component::content_revision`]; a fresh component must never alias a
    /// slot left by a dropped one (its `Arc` address can be recycled), so the
    /// revision carries this monotone id instead of a pointer.
    revision_id: u64,
    state: Mutex<AssistantState>,
    /// Persistent body cache, one slot per rendered segment in render order.
    /// Before the cache the component built a throwaway [`Markdown`] per
    /// segment on every frame, so a settled message re-parsed, re-wrapped and
    /// re-padded its whole body per frame against an always-cold cache.
    cache: Mutex<Vec<Option<SegmentCache>>>,
    /// Per-block memo of rendered inline-image rows, indexed by the block's
    /// position in the message (see [`AssistantImageRows`]). The message is
    /// immutable for the component's life, so the position identifies the
    /// block and only the width and the terminal capability generation can
    /// move the rows.
    image_rows: Mutex<Vec<Option<AssistantImageRows>>>,
    output_pad: usize,
    /// `" ".repeat(output_pad)`, built ONCE per component (see
    /// [`AssistantMessageComponent::new`]). `output_pad` is fixed at
    /// construction — the transcript rebuilds the component instead of
    /// mutating it — so the pad is an invariant; building it inside
    /// `render_into` allocated one `String` per settled assistant message per
    /// frame only to drop it again.
    pad: String,
}

struct AssistantState {
    message: Arc<AssistantMessage>,
    hide_thinking: bool,
    /// Shared live hidden-thinking label (`ctx.ui.setHiddenThinkingLabel`,
    /// upstream `hiddenThinkingLabel`): `None` = the default "Thinking...".
    /// Every assistant component shares the app's slot, so a relabel reaches
    /// already-rendered entries without rebuilding the transcript.
    hidden_label: Arc<Mutex<Option<String>>>,
}

/// One body segment the assistant render materializes: a non-empty text
/// block, or a run of non-empty thinking blocks.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SegmentKind {
    Text,
    Thinking,
}

/// Cache key of one rendered body segment: every *mutable* input the render
/// path reads for that segment — the viewport width, `hideThinkingBlock`
/// plus the live hidden-thinking label (thinking runs), the
/// `markdown.mermaid` snapshot (text blocks), and the active theme's
/// generation. The rendered lines carry theme colors, so a swap must miss
/// ([`Theme::generation`] bumps on every install).
///
/// The source text is deliberately NOT part of the key: the component holds
/// an `Arc<AssistantMessage>` and never mutates it (the transcript rebuilds
/// the component — `new_from` — instead of editing the message), so the
/// segment at a given render position cannot change for the component's
/// life. Storing the text here cost one retained copy per segment plus a
/// full `==` memcmp per frame; the cache slot index identifies the segment
/// (the kind is kept as a cheap defensive check).
///
/// `tools_expanded` is deliberately not a factor: it drives
/// `ToolExecutionComponent` only and cannot change these lines.
#[derive(Debug)]
struct SegmentKey {
    kind: SegmentKind,
    width: usize,
    hidden: bool,
    label: String,
    mermaid: MermaidRenderingMode,
    theme_generation: u64,
}

/// One cached body segment: the key it was rendered for, plus the final
/// lines the frame extends (markdown lines for a text block, painted lines
/// for a visible thinking run, the label line for a hidden run).
struct SegmentCache {
    key: SegmentKey,
    lines: Vec<String>,
}

/// Memo of one inline image block's rendered rows (the
/// [`AssistantMessageComponent`] image arm): the protocol escape lines (or the
/// `[Image: …]` fallback) are a pure function of the immutable image payload,
/// the render width and the resolved terminal capabilities. Without the memo
/// every frame — every spinner tick — re-decoded the base64 prefix and
/// re-encoded the whole protocol payload, an O(image) cost the tool-result
/// image path already avoids through [`ImageRowsCache`].
struct AssistantImageRows {
    width: usize,
    capabilities_generation: u64,
    rows: Vec<String>,
}

/// The borrowed form of a [`SegmentKey`]: what the render knows about a
/// segment before it knows whether the cache hits. Comparing borrows keeps
/// the hit path free of per-frame key allocations (only the reused lines are
/// copied out).
struct SegmentQuery<'a> {
    kind: SegmentKind,
    text: &'a str,
    width: usize,
    hidden: bool,
    label: &'a str,
    mermaid: MermaidRenderingMode,
    theme_generation: u64,
}

/// Monotone component identity for the frame cache (see
/// [`AssistantMessageComponent::revision_id`]).
static NEXT_ASSISTANT_COMPONENT_ID: AtomicU64 = AtomicU64::new(1);

/// Live thinking block of the in-flight assistant entry: the streaming
/// counterpart of [`AssistantMessageComponent`]'s thinking arm. Upstream
/// creates the assistant component on `message_start` and re-renders it on
/// every `message_update`, so the thinking block is visible — dim
/// `thinkingText` markdown, or the hidden-thinking label — while the provider
/// streams it; pir used to render thinking only once the turn settled (the
/// `ChatEntry::Streaming` accumulator carried text alone), which left the
/// whole thinking phase with no visible content at all.
///
/// The lines are exactly what [`render_segment_lines`] materializes for a
/// visible/hidden thinking run at the same width and padding, so the settled
/// [`AssistantMessageComponent`] that replaces this child at `message_done`
/// renders the identical block. The body drives the same incremental renderer
/// as the live markdown body ([`StreamingRender`]): a delta extends the
/// accumulated text in place and only the mutable tail is re-parsed and
/// re-painted, where the previous memo re-rendered the whole run per delta.
pub struct StreamingThinking {
    /// The accumulated thinking body, trimmed — the settled arm renders the
    /// trimmed run — plus the incremental render state of its final lines.
    body: Mutex<StreamingRender>,
    /// Whitespace after the last non-whitespace byte of the delta path.
    /// `full.trim()` would drop it until a later delta completes the line;
    /// holding it here keeps the delta path byte-identical to the snapshot
    /// path without rescanning the accumulated body.
    pending_whitespace: Mutex<String>,
    output_pad: usize,
    /// `settings.hideThinkingBlock`: collapse to the label line.
    hidden: bool,
    /// The app's shared live hidden-thinking label slot.
    label: Arc<Mutex<Option<String>>>,
    /// Memo of the hidden posture's single row (see [`HiddenThinkingRow`]).
    hidden_row: Mutex<Option<HiddenThinkingRow>>,
}

/// Call counters for the thinking sanitizer (`sanitize_terminal_text`), the
/// measurement seam for the per-delta path: `set_text_growing` records the
/// FULL accumulated body it scans, `set_text_growing_delta` only the new
/// delta. Tests pin that N deltas do not rescan the accumulated body.
#[doc(hidden)]
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct ThinkingWork {
    pub sanitize_calls: u64,
    pub sanitize_bytes: u64,
}

static THINKING_SANITIZE_CALLS: AtomicU64 = AtomicU64::new(0);
static THINKING_SANITIZE_BYTES: AtomicU64 = AtomicU64::new(0);

/// Memo of [`StreamingThinking`]'s hidden-posture row: `{pad}{label}` painted
/// italic in `ThinkingText`.
///
/// The key is the row's complete input set. The label text is the live value
/// read out of the shared slot (`ctx.ui.setHiddenThinkingLabel` rewrites it
/// under the same mutex this render reads it through); the padding is
/// `StreamingThinking::output_pad`; and the palette participates through
/// [`Theme::generation`] — `fg`/`italic` are pure reads of the theme installed
/// at that generation. The render width is deliberately NOT part of the key:
/// the hidden row is padded to `output_pad` only, no part of it reads the
/// width. Without the memo the row clones the label and re-styles it
/// (`fg` + `italic` + the painted copy) on every frame.
struct HiddenThinkingRow {
    row: String,
    label: String,
    output_pad: usize,
    theme_generation: u64,
}

/// Tool-execution phase (upstream `ToolExecutionComponent` background
/// selection: `isPartial` → pending; else `result.isError`, tool-execution.ts:271-275).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ToolPhase {
    Pending,
    Success,
    Error,
    /// A plugin gate blocked the call before dispatch (awaiting a decision):
    /// painted on the amber `toolBlockedBg`, never on the error red.
    Blocked,
}

// ---------------------------------------------------------------------------
// Call-line formatting — port of upstream `core/tools/render-utils.ts` and
// `core/tools/renderers/{bash,read,edit,write,grep,find,ls}.ts`.
// ---------------------------------------------------------------------------

/// Outcome of upstream `str(value)` (render-utils.ts:25-29): strings pass
/// through, null/undefined become "" and any other JSON type is `null`.
pub(crate) enum ArgStr<'a> {
    Str(&'a str),
    Empty,
    Invalid,
}

/// The process-level environment the call-line formatters read: the cwd
/// (`getCompactReadClassification` resolves relative read paths against it),
/// the `HOME`/`USERPROFILE` home prefix (`shortenPath`) and `PI_PACKAGE_DIR`
/// (the package-docs tier of the classification).
///
/// Captured once ([`with_call_line_env`]): the process never moves its cwd —
/// `std::env::set_current_dir` appears nowhere in `src/`, the JS runtime's
/// `process.chdir` throws, and the Node shim deliberately omits a `chdir` —
/// and the TUI does not mutate these variables after startup, so the previous
/// per-call `current_dir()`/`var` reads were pure syscall overhead. The
/// generation is part of the [`CallRowsCache`] key and is bumped by
/// [`refresh_call_line_env`] (the hook a future chdir/env mutation must call).
#[derive(Debug)]
pub(crate) struct CallLineEnv {
    /// `current_dir()` at capture time; `"."` when unavailable (the old
    /// per-call fallback).
    cwd: std::path::PathBuf,
    /// `HOME`, then `USERPROFILE` — exactly the old `shorten_path` fallback
    /// (`var`, not `var_os`, so a non-UTF-8 value still falls through).
    home: Option<String>,
    /// `PI_PACKAGE_DIR` at capture time (`config::env::package_dir`).
    package_dir: Option<std::path::PathBuf>,
}

/// The once-captured environment cell. The `OnceLock` keeps the steady path
/// free of repeated captures; the `RwLock` exists only so
/// [`refresh_call_line_env`] can re-capture in place (call-line formatting is
/// memoized, so the uncontended read costs nothing per frame).
static CALL_LINE_ENV: OnceLock<RwLock<CallLineEnv>> = OnceLock::new();

/// Bumped on every re-capture; every block's call-line cache keys on it.
static CALL_LINE_ENV_GENERATION: AtomicU64 = AtomicU64::new(0);

/// Collapsed read preview (renderers/read.ts:130).
const READ_PREVIEW_LINES: usize = 10;
/// Collapsed write content preview (renderers/write.ts:117).
const WRITE_PREVIEW_LINES: usize = 10;
/// Collapsed grep preview (renderers/grep.ts:49).
const GREP_PREVIEW_LINES: usize = 15;
/// Collapsed find preview (renderers/find.ts:46).
const FIND_PREVIEW_LINES: usize = 20;
/// Collapsed ls preview (renderers/ls.ts:39).
const LS_PREVIEW_LINES: usize = 20;
/// Collapsed user-bash preview (components/bash-execution.ts:19).
const BASH_EXECUTION_PREVIEW_LINES: usize = 20;
/// Collapsed codemode script preview (extensions/codemode/renderer.ts:22).
const CODEMODE_PREVIEW_LINES: usize = 10;

/// Memoized scan of a `write` block's content ([`write_call_text`]), keyed by
/// the args `Arc` (the `Value` behind it is never mutated in place, so pointer
/// identity covers the whole content).
///
/// The collapsed preview only needs the first [`WRITE_PREVIEW_LINES`] lines
/// plus the trimmed total, yet the old shape normalized and split the WHOLE
/// file content on every render. The memo retains the CR/tab decision and the
/// head, so a re-render of unchanged args (a palette swap or an expansion
/// toggle) no longer scans the full content; a steady frame does not call this
/// path at all (the call rows are cached).
#[derive(Debug)]
pub(crate) struct WritePreviewCache {
    args: Arc<serde_json::Value>,
    /// `content.contains('\r') || content.contains('\t')` at capture time.
    needs_normalization: bool,
    /// The first `head_lines` normalized lines, trailing blank lines already
    /// excluded through `total`, joined with `'\n'`.
    head: String,
    /// Number of lines in `head` (`head.split('\n').take(head_lines)`).
    head_lines: usize,
    /// Total normalized lines after trimming trailing blank lines.
    total: usize,
}

/// `getRenderablePreviewInput` (renderers/edit.ts:59-82): `edits[]` string
/// pairs win; the legacy single `oldText`/`newText` pair is tolerated.
/// Upstream `getRenderablePreviewInput` (renderers/edit.ts:64-85) plus the
/// `argsKey` (`JSON.stringify({path, edits})`): the edit preview input the
/// scheduler computes and the renderer validates against.
#[derive(Debug, Clone, PartialEq)]
pub struct EditPreviewInput {
    pub path: String,
    /// `(oldText, newText, replaceAll)` in arg order.
    pub edits: Vec<(String, String, bool)>,
    /// Identity of the parsed input — a preview whose key no longer matches
    /// the block's current args is stale (upstream `previewArgsKey`).
    pub args_key: String,
}

/// Upper bound on the intra-line LCS table (`old_tokens * new_tokens`). The
/// diff runs in the render path over model/tool-controlled `oldText`/`newText`,
/// so an unbounded table would let one long single-line edit allocate hundreds
/// of MB (or abort the TUI) per edit pair. At 4 bytes per cell (`u32`) the
/// table peaks at ~1.3 MB; real code lines sit far below this.
const INTRA_LINE_DIFF_MAX_CELLS: usize = 250_000;

/// Upper bound on `old_tokens + new_tokens`. This also bounds the token span
/// vectors (~16 bytes each) and covers the `n == 0 || m == 0` case, where
/// `n * m == 0` would otherwise leave the token count unbounded. 65_536
/// tokens cap the vectors at ~1 MB.
const INTRA_LINE_DIFF_MAX_TOKENS: usize = 65_536;

/// A parsed display-diff line. `#[doc(hidden)] pub` (with public fields):
/// `tests/suites/tui_messages_units.rs` asserts the parsed shape directly,
/// and there is no other surface that keeps those assertions unweakened.
#[doc(hidden)]
pub struct ParsedDiffLine {
    pub prefix: char,
    pub line_num: String,
    pub content: String,
}

/// Which limited-result warning shape a trimmed body uses (grep/find/ls
/// renderers). `#[doc(hidden)] pub` for `tests/suites/tui_messages_units.rs`.
#[doc(hidden)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LimitedResultKind {
    Grep,
    Find,
    Ls,
}

/// `COMPACT_RESOURCE_FILE_NAMES` (read.ts:26).
const COMPACT_RESOURCE_FILE_NAMES: [&str; 5] = [
    "AGENTS.override.md",
    "AGENTS.md",
    "AGENTS.MD",
    "CLAUDE.md",
    "CLAUDE.MD",
];

#[derive(PartialEq, Eq)]
enum CompactReadKind {
    Docs,
    Resource,
    Skill,
}

struct CompactReadClassification {
    kind: CompactReadKind,
    label: String,
}

/// Collapsed generic preview length (tool-execution.ts:23
/// `FALLBACK_PREVIEW_LINES`).
const FALLBACK_PREVIEW_LINES: usize = 10;
/// Collapsed shell output preview length (renderers/bash.ts:18
/// `BASH_PREVIEW_LINES`).
const BASH_PREVIEW_LINES: usize = 5;

/// Ctrl+O on a truncated shell block reads at most this many physical lines
/// from the spill file (`details.fullOutputPath`) and at most this many bytes.
/// The file itself is memory-mapped, never loaded as one `String`; a missing,
/// empty, non-UTF-8 or over-budget file falls back to the in-memory tail.
const SPILL_EXPAND_PREVIEW_LINES: usize = 2048;
const SPILL_EXPAND_PREVIEW_BYTES: usize = 2 * 1024 * 1024;

/// The `Theme::bg` opener/closer escapes for `color` — `Theme::bg` renders
/// exactly `{open}{text}\x1b[49m`, so painting an empty string splits the pair
/// out for the row builders below. Both are empty when the palette carries no
/// background for `color` (`Theme::bg` then returns its text untouched).
pub(crate) struct BgEdges {
    open: String,
    close: String,
}

/// One block's memoized background escape pair ([`tool_bg_edges`]).
struct BgEdgesCache {
    generation: u64,
    color: ThemeColor,
    edges: Arc<BgEdges>,
}

/// Tool execution component (upstream `ToolExecutionComponent`, default
/// shell): an unpainted spacer row, then the `toolPendingBg`/
/// `toolSuccessBg`/`toolErrorBg` box (1-cell x/y padding) holding the call
/// line and, once a result exists, the output preview.
pub struct ToolExecutionComponent {
    state: Mutex<ToolState>,
    /// Upstream `ToolExecutionComponent.setExpanded(app.tools.expand)`
    /// (interactive-mode.ts:4557-4575): the app-level Ctrl+O toggle is shared
    /// with every block and read live, so expansion applies on the next frame
    /// without rebuilding the transcript.
    tools_expanded: Arc<AtomicBool>,
}

pub(crate) struct ToolState {
    tool_name: String,
    args: Arc<serde_json::Value>,
    output: Arc<str>,
    is_error: bool,
    /// A plugin gate blocked the call (the tool never ran).
    blocked: bool,
    /// Monotonic `durationMs` from `tool_execution_end`.
    duration_ms: Option<u64>,
    /// Still running (upstream `isPartial`): pending background, call only.
    pending: bool,
    /// Final result `details` (upstream renderers read `result.details`).
    details: Option<Arc<serde_json::Value>>,
    /// Wall clock at pending-block creation (upstream shell `startedAt`).
    started_at: Option<std::time::Instant>,
    /// Edit live preview (upstream `EditCallRenderComponent.preview`).
    preview: Option<super::app::ToolPreview>,
    /// Memoized call line and its wrapped rows for this block (see
    /// [`CallRowsCache`]).
    call_rows: Option<CallRowsCache>,
    /// Memoized content scan of a `write` block (see [`WritePreviewCache`]).
    write_preview: Option<WritePreviewCache>,
    /// Memoized `argsKey` of this block's args (see [`PreviewKeyCache`]).
    preview_key: Option<PreviewKeyCache>,
    /// Memoized rendered preview diff text of this block (see
    /// [`PreviewDiffCache`]).
    preview_diff_text: Option<PreviewDiffCache>,
    /// Memoized rendered result section of this block (see
    /// [`ResultRowsCache`]).
    result_rows: Option<ResultRowsCache>,
    /// Memoized background escape pair of this block (see [`BgEdgesCache`]).
    bg_edges: Option<BgEdgesCache>,
    /// Memoized rendered timer tail of this block (see
    /// [`TimerTailCache`]).
    timer_tail: Option<TimerTailCache>,
    /// Memoized rendered rows of a `!`/`!!` bash block (see
    /// [`UserBashRowsCache`]).
    user_bash_rows: Option<UserBashRowsCache>,
    /// Memoized rows of the edit box's preview body (see
    /// [`EditPreviewRowsCache`]).
    edit_preview_rows: Option<EditPreviewRowsCache>,
    /// Memoized rows of the edit box's args-rebuilt legacy body (see
    /// [`EditLegacyRowsCache`]).
    edit_legacy_rows: Option<EditLegacyRowsCache>,
    /// Memoized rows of the edit result section below the box (see
    /// [`EditResultRowsCache`]).
    edit_result_rows: Option<EditResultRowsCache>,
    /// Tool-result image blocks (upstream `ToolExecutionComponent`'s
    /// `imageComponents`): rendered after the tool box through the same
    /// Kitty/iTerm2 path assistant images and `/image` use.
    images: Arc<Vec<ImageContent>>,
    /// Memoized rendered image rows (see [`ImageRowsCache`]).
    image_rows: Option<ImageRowsCache>,
}

/// Memo of one block's rendered result-image rows. The source images are
/// `Arc`-shared with the chat entry (immutable for the block's lifetime), so
/// pointer identity plus the render width and capability generation answers
/// "did anything move?" without hashing the base64 payload per frame.
struct ImageRowsCache {
    images: Arc<Vec<ImageContent>>,
    width: usize,
    capabilities_generation: u64,
    rows: Vec<String>,
}

/// Memo of one block's rendered result section ([`render_result_section`]):
/// every input its rows were built from, cheap to compare. Both payload
/// `Arc`s are held — not just their addresses — so pointer identity stays
/// sound: the buffer behind them cannot be freed and its address recycled by
/// a different value while the cache holds it. The tool name is fixed per
/// component and the box width/phase feed the key through `width` and the
/// `pending`/`is_error` pair. The timer tail is deliberately NOT part of the
/// key: a clock tick repaints only that one row (see [`cached_timer_tail`]),
/// so a pending shell block with a 50 KiB output no longer re-styles and
/// re-wraps the whole body every 0.1 s.
struct ResultRowsKey {
    output: Arc<str>,
    details: Option<Arc<serde_json::Value>>,
    expanded: bool,
    width: usize,
    theme_generation: u64,
    pending: bool,
    is_error: bool,
    duration_ms: Option<u64>,
}

/// Memo of one block's rendered result section: the final padded/painted rows
/// (background escapes included) exactly as the section renderer produced
/// them last time, so a frame whose block did not change re-pushes these rows
/// instead of re-rendering the body.
struct ResultRowsCache {
    key: ResultRowsKey,
    rows: Arc<Vec<String>>,
}

/// The result-section branch [`render_result_section`] dispatches to for a
/// tool name — shell box, one of the per-tool renderers, or the generic
/// fallback. Part of the SHARED memo key below: the shared memo outlives a
/// component, so the branch must be identified by value, not by the
/// component's (immutable) tool-name field.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
enum ResultRenderer {
    Shell,
    Read,
    Write,
    Grep,
    Find,
    Ls,
    Subagent,
    Other,
}

/// Identity of one result-section render for the shared memo: every input
/// [`render_result_section`] reads, in a form that costs nothing to compare.
///
/// The payload `Arc`s are held BY the key (not just their addresses), exactly
/// like [`ResultRowsKey`], so pointer identity stays sound for the cache's
/// whole lifetime: the buffer behind a key cannot be freed and its address
/// recycled while the entry is cached. `args` feeds the read renderer's
/// language lookup; the renderer tag stands in for the otherwise
/// component-owned tool name.
#[derive(Clone)]
struct ResultSharedKey {
    renderer: ResultRenderer,
    output: Arc<str>,
    details: Option<Arc<serde_json::Value>>,
    args: Arc<serde_json::Value>,
    expanded: bool,
    width: usize,
    theme_generation: u64,
    pending: bool,
    is_error: bool,
    duration_ms: Option<u64>,
}

/// Process-wide, FIFO-bounded memo of tool-block result-section rows keyed on
/// [`ResultSharedKey`].
///
/// [`ResultRowsKey`] lives on the component, so any rebuild throws the
/// rendered section away — and the backward search walk rebuilds constantly:
/// it probes candidate pages through a scratch [`ChatContainer`](super::app::ChatContainer),
/// materializes a hit into the live band (a fresh component tree for the same
/// entries), and every query edit restarts it (PIR-TUI-039). On a session of
/// ~50 KB shell results the collapsed shell branch styles and wraps the WHOLE
/// body per block (~8-24 ms in a debug build, measured), so re-rendering a
/// band of it is the multi-second cost. The shared memo serves the rows the
/// same entry revision already rendered — in ANOTHER container, component or
/// frame — through the exact same renderer, so every served row is what a
/// cold render would have produced (the p15 lane pins this with a cold-render
/// byte comparison).
///
/// Bounded two ways: entry count and the payload bytes the keys keep alive
/// (the rows themselves are only a block's visible rows). Eviction is FIFO —
/// a bound, not a policy: a miss just re-renders.
#[derive(Default)]
struct ResultSharedMemo {
    map: std::collections::HashMap<ResultSharedKey, Arc<Vec<String>>>,
    order: std::collections::VecDeque<ResultSharedKey>,
    payload_bytes: usize,
}

/// Entries retained by [`RESULT_SHARED_MEMO`] before the oldest evicts.
const RESULT_SHARED_MEMO_MAX_ENTRIES: usize = 1024;
/// Payload bytes (tool outputs/details behind the keys) retained by
/// [`RESULT_SHARED_MEMO`] before the oldest evict.
const RESULT_SHARED_MEMO_MAX_PAYLOAD_BYTES: usize = 16 * 1024 * 1024;

static RESULT_SHARED_MEMO: OnceLock<Mutex<ResultSharedMemo>> = OnceLock::new();

/// Memo of the block's rendered call line AND its wrapped rows (see
/// [`ensure_call_rows`]). The call text is a pure function of the (immutable)
/// tool name, the args `Arc`, `expanded`, the active theme and — for the
/// file-tool formatters, which resolve `HOME`/cwd (`shortenPath`,
/// `getCompactReadClassification`) — the [`CallLineEnv`] snapshot generation,
/// so every input is in the key and a steady frame re-pushes the stored rows.
/// The rows are that text wrapped to the box content width, so `width` is the
/// CONTENT width the wrap ran at — a box-width change re-wraps.
struct CallRowsCache {
    args: Arc<serde_json::Value>,
    expanded: bool,
    blocked: bool,
    theme_generation: u64,
    /// [`call_line_env_generation`] the text was formatted under.
    env_generation: u64,
    /// Box content width the rows were wrapped to.
    width: usize,
    /// The call text the rows were wrapped from.
    text: String,
    /// The wrapped call line (`wrap_text_with_ansi(&text, width)`).
    rows: Vec<String>,
}

/// Memo of one block's rendered timer tail (see [`cached_timer_tail`]).
///
/// The settled tail (`Took X`) is a pure function of the recorded
/// `duration_ms` — the state every finished block sits in for the rest of the
/// process — so it is rendered once and re-served; that is what keeps a long
/// transcript's steady frame free of the per-block `format!` pair. The live
/// postures (pending, or settled without a recorded duration) tick with the
/// wall clock quantized to [`timer_display_tick`] — the precision
/// `format_duration` displays — so spinner frames inside one 0.1 s window all
/// hit and the boundary rebuilds the text exactly once.
struct TimerTailCache {
    pending: bool,
    duration_ms: Option<u64>,
    /// The `started_at`-derived display tick in ms; `None` when the clock is
    /// not an input (settled with a recorded duration).
    elapsed_ms: Option<u64>,
    /// The rendered tail; `None` when the block shows no timer at all.
    text: Option<Arc<str>>,
}

/// Memo of [`edit_preview_input`]'s `argsKey` for the block's args — the parse
/// reads nothing else. The per-frame preview validation otherwise re-parses
/// and JSON-serializes the whole `edits[]` array, re-copying every
/// `oldText`/`newText` of the call on every frame.
struct PreviewKeyCache {
    args: Arc<serde_json::Value>,
    args_key: Option<String>,
}

/// Memo of [`render_diff_text`]'s body for the block's live preview diff. The
/// body is a pure function of exactly two inputs — the diff text and the
/// active theme (every `with_theme` in the pipeline reads the process
/// palette, and [`Theme::generation`] keys it) — so both participate in the
/// key. The width-dependent wrapping and padding run on the RETURNED string,
/// in `render_edit_block`, so neither `width` nor `expanded` is a factor here.
///
/// The diff is keyed by CONTENT: `preview.diff` is a plain `String` whose
/// buffer address the allocator may recycle for a later, different diff, so
/// pointer identity could alias a stale hit while a content compare cannot. A
/// hit pays one `str` compare plus the single clone of the cached body that
/// replaces the per-line `parse_diff_line`/`replace_tabs_cow`/`format!`/
/// `theme.fg` chain and the final `join`.
struct PreviewDiffCache {
    diff: String,
    theme_generation: u64,
    text: String,
}

/// Per-frame work counters for the tool block's caches — a measurement seam in
/// the spirit of `TuiCore`'s [`FrameWork`](crate::core::FrameWork): one
/// relaxed add per rebuild, no allocation, no lock.
///
/// A steady frame (unchanged inputs) must leave every counter at zero; that is
/// the invariant `tests/tui_frame_reuse.rs` pins. When a frame still allocates,
/// this attributes the work to the exact memo that rebuilt.
#[doc(hidden)]
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct ToolMemoWork {
    /// Frames the shell/user-bash/edit paths rendered.
    pub frames: u64,
    /// `format_block_call_text` runs (only on a memo key miss).
    pub call_text_formats: u64,
    /// `wrap_text_with_ansi` runs for the call line (key miss or width move).
    pub call_rows_rewraps: u64,
    /// `CallRowsCache` slot stores.
    pub call_rows_rebuilds: u64,
    /// `BgEdgesCache` rebuilds (palette generation or phase color moved).
    pub bg_rebuilds: u64,
    /// `TimerTailCache` rebuilds (the tail text is re-rendered).
    pub tail_rebuilds: u64,
    /// `ResultRowsCache` (shell/read/... result section) rebuilds.
    pub result_rebuilds: u64,
    /// Result sections served from the process-wide [`ResultSharedMemo`]
    /// without re-rendering (a rebuilt component meeting a rendered entry
    /// revision — the search walk's probe/materialize path).
    pub result_shared_hits: u64,
    /// `EditPreviewRowsCache` (edit box preview body) rebuilds.
    pub preview_rebuilds: u64,
    /// `EditLegacyRowsCache` (edit box args-rebuilt body) rebuilds.
    pub legacy_rebuilds: u64,
    /// `EditResultRowsCache` (edit result section) rebuilds.
    pub edit_result_rebuilds: u64,
    /// `UserBashRowsCache` (whole `!`/`!!` block) rebuilds.
    pub user_bash_rebuilds: u64,
}

/// The atomics behind [`ToolMemoWork`] (relaxed: counters, not sync).
struct ToolMemoWorkCounters {
    frames: AtomicU64,
    call_text_formats: AtomicU64,
    call_rows_rewraps: AtomicU64,
    call_rows_rebuilds: AtomicU64,
    bg_rebuilds: AtomicU64,
    tail_rebuilds: AtomicU64,
    result_rebuilds: AtomicU64,
    result_shared_hits: AtomicU64,
    preview_rebuilds: AtomicU64,
    legacy_rebuilds: AtomicU64,
    edit_result_rebuilds: AtomicU64,
    user_bash_rebuilds: AtomicU64,
}

static TOOL_MEMO_WORK: ToolMemoWorkCounters = ToolMemoWorkCounters {
    frames: AtomicU64::new(0),
    call_text_formats: AtomicU64::new(0),
    call_rows_rewraps: AtomicU64::new(0),
    call_rows_rebuilds: AtomicU64::new(0),
    bg_rebuilds: AtomicU64::new(0),
    tail_rebuilds: AtomicU64::new(0),
    result_rebuilds: AtomicU64::new(0),
    result_shared_hits: AtomicU64::new(0),
    preview_rebuilds: AtomicU64::new(0),
    legacy_rebuilds: AtomicU64::new(0),
    edit_result_rebuilds: AtomicU64::new(0),
    user_bash_rebuilds: AtomicU64::new(0),
};

/// Memo of one `!`/`!!` bash block's rendered rows ([`render_user_bash`]).
///
/// The block's rows are a pure function of the args `Arc` (the `userBash`
/// marker, `command`, `exitCode`, `cancelled`, `excludeFromContext`; the
/// `Value` behind the `Arc` is never mutated in place), the output `Arc`, the
/// pending/expanded flags, the frame width and the palette generation — all
/// cheap to key, pointer identity included. A settled block is a guaranteed
/// hit, so the steady frame re-pushes the stored rows instead of re-styling
/// and re-wrapping the header, the whole preview body and every status tail
/// (the pre-memo shape rebuilt all of them, with one `String` per visual
/// line, on every frame).
struct UserBashRowsCache {
    args: Arc<serde_json::Value>,
    output: Arc<str>,
    pending: bool,
    expanded: bool,
    width: usize,
    theme_generation: u64,
    rows: Vec<String>,
}

/// Memo of the edit box's preview body rows ([`render_edit_block`]): the
/// wrapped, `box`-painted rows of the preview diff (or its error text).
///
/// The body is keyed by its INPUTS, not by the rendered text: the preview
/// strings are plain `String`s (CONTENT key, like [`PreviewDiffCache`] — their
/// buffers can be recycled) and the body is a pure function of the diff/error
/// text, the palette generation and the box width, so a steady frame serves
/// the stored rows without even cloning the body out of [`PreviewDiffCache`].
struct EditPreviewRowsCache {
    error: Option<String>,
    diff: Option<String>,
    bg_color: ThemeColor,
    width: usize,
    theme_generation: u64,
    rows: Vec<String>,
}

/// Memo of the edit box's args-rebuilt legacy body rows
/// ([`edit_result_body`], the posture with no preview and no `details`): the
/// body re-parses and re-styles the call's `edits[]` on every frame, so the
/// painted rows are keyed on the body's inputs — the args `Arc`, the output
/// `Arc`, `is_error`, the box width and the palette generation.
struct EditLegacyRowsCache {
    args: Arc<serde_json::Value>,
    output: Arc<str>,
    is_error: bool,
    bg_color: ThemeColor,
    width: usize,
    theme_generation: u64,
    rows: Vec<String>,
}

/// Memo of the edit result section's rows (the unpainted part below the box,
/// [`edit_result_section`]): the section re-renders the whole result diff
/// (`render_diff_text`) or the error text every frame, so its rows are keyed
/// on the same inputs the body builder reads — the output/details `Arc`s (the
/// [`ResultRowsKey`] posture), `is_error`, the preview's error/diff text (the
/// section is skipped when either repeats the preview) and the palette
/// generation. An empty `rows` means the section renders nothing.
struct EditResultRowsCache {
    output: Arc<str>,
    details: Option<Arc<serde_json::Value>>,
    is_error: bool,
    preview_error: Option<String>,
    preview_diff: Option<String>,
    width: usize,
    theme_generation: u64,
    rows: Vec<String>,
}

/// The result section of one tool block: the rows between the call line and
/// the box bottom padding (the output body and truncation warnings), written
/// into the canvas. Split out of
/// [`ToolExecutionComponent::render_into`] so the whole section can be memoized
/// (see [`ResultRowsCache`]) — it is the frame's most expensive piece, and a
/// block whose inputs did not change re-pushes the stored rows instead of
/// re-rendering the body.
///
/// `is_shell`/`is_timed` are derived from the (fixed) tool name by the caller.
/// The `Elapsed X` / `Took X` timer row is deliberately NOT rendered here: the
/// caller appends it after the cached rows, so a clock tick rebuilds only that
/// one row (see [`cached_timer_tail`]).
/// The caller-derived memo inputs of [`render_result_section`], bundled so
/// the function surface stays named.
#[derive(Clone, Copy)]
pub(crate) struct ResultSectionCtx<'a> {
    is_shell: bool,
    is_timed: bool,
    expanded: bool,
    width: usize,
    bg_open: &'a str,
    bg_close: &'a str,
}

// Sub-module surfaces: the items below the facade keep their historical
// `pir_tui::messages::…` paths through these glob re-exports.
mod assistant;
#[allow(unused_imports)] // impl-only module: the facade declares the types
pub(crate) use assistant::*;
mod compact_read;
#[allow(unused_imports)] // impl-only module: the facade declares the types
pub(crate) use compact_read::*;
mod edit_preview;
pub use edit_preview::*;
mod sanitize;
#[allow(unused_imports)] // impl-only module: the facade declares the types
pub(crate) use sanitize::*;
mod skill_invocation;
mod subagent_result;
pub use subagent_result::*;
mod tool_call_text;
pub use tool_call_text::*;
mod tool_execution;
pub use tool_execution::*;
mod tool_mask;
pub use tool_mask::*;
mod tool_preview;
pub use tool_preview::*;
mod tool_result;
#[allow(unused_imports)] // impl-only module: the facade declares the types
pub(crate) use tool_result::*;
mod tool_rows;
#[allow(unused_imports)] // impl-only module: the facade declares the types
pub(crate) use tool_rows::*;
mod tool_timer;
#[allow(unused_imports)] // impl-only module: the facade declares the types
pub(crate) use tool_timer::*;
mod user_bash;
#[allow(unused_imports)] // impl-only module: the facade declares the types
pub(crate) use user_bash::*;
mod user_message;
pub use user_message::*;
