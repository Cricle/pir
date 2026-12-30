//! The summarization engine: message serialization, the chunk writer, span
//! framing, retry/usage plumbing and the file-operation ledger.
//!
//! Moved VERBATIM out of `pir-session::compaction` (C2 extraction): every item
//! here is pure `pir_ai_types::{Message, Model, Usage}` math with no session
//! store, no projection type and no filesystem access. `pir-session`'s
//! `compaction` module re-exports these names at their historical paths, so
//! `pir_session::compaction::serialize_conversation` &c. resolve unchanged.
//!
//! `crate::chunking` and `crate::evidence` address these items through
//! `super::` exactly as they did inside `pir-session` (this module is glob
//! re-exported at the crate root for that reason).

use std::sync::Arc;

use serde_json::Value as JsonValue;

use pir_ai_types::util::now_ms;
use pir_ai_types::{
    estimate_request_context_tokens, text_token_units, AssistantMessage, CompactionConfig,
    ContentBlock, Context, Message, MessageSequence, Model, StopReason, TextContent, UserMessage,
    UserRole,
};

use crate::algorithm::ProjectedEntry;
use crate::chunking;
use crate::prompts;

// `CompleteFn` and `Usage` are names the sibling modules address as
// `super::CompleteFn` / `super::Usage`.
pub use pir_ai_types::{CompleteFn, Usage};

// ============================================================================
// Summarization retry signaling
// ============================================================================

/// One summarizer retry transition (upstream `RetryCallbacks`,
/// ai/src/utils/retry.ts:148-161; the session maps these onto
/// `summarization_retry_*` events).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SummarizationRetryEvent {
    /// A retry was scheduled, before its backoff (upstream
    /// `onRetryScheduled`).
    Scheduled {
        attempt: u32,
        max_attempts: u32,
        delay_ms: u64,
        error_message: String,
    },
    /// The backoff elapsed and the call is being re-issued (upstream
    /// `onRetryAttemptStart`).
    AttemptStart,
    /// The retry loop closed (upstream `onRetryFinished`).
    Finished,
}

/// Observer for [`SummarizationRetryEvent`] values (the session installs one
/// around a compaction/branch-summary run; see [`with_summarization_retry`]).
pub type SummarizationRetryObserver = Arc<dyn Fn(SummarizationRetryEvent) + Send + Sync>;

tokio::task_local! {
    /// The observer active for the summarization call(s) of ONE compaction or
    /// branch-summary run. Task-local so concurrent sessions never see each
    /// other's retries and no compaction signature carries session state.
    static SUMMARIZATION_RETRY_OBSERVER: SummarizationRetryObserver;
    /// The agent-level retry policy this run's summarizer calls use (upstream
    /// `completeSummarization` passes `this._retryPolicy()`). An installed
    /// `None` means retries are disabled; a caller with no task-local (a
    /// standalone compaction) keeps
    /// [`pir_ai_types::util::AgentRetryPolicy::default`].
    static SUMMARIZATION_RETRY_POLICY: Option<pir_ai_types::util::AgentRetryPolicy>;
    /// The run's abort signal, so a backoff sleep is cancelled with the run
    /// instead of sleeping through it (upstream `retryAssistantCall`'s
    /// `signal`).
    static SUMMARIZATION_RETRY_SIGNAL: Option<pir_ai_types::AbortSignal>;
}

/// Scope `future` with `observer` as the summarizer retry observer. The
/// session wraps each compaction/branch-summary run, so every nested
/// summarizer call (history + split-turn prefix + chunk folds) reports its
/// retries to that run's session-event channel.
///
/// Retry policy and abort signal are explicitly scoped to their defaults
/// ([`pir_ai_types::util::AgentRetryPolicy::default`], no signal); a session
/// host that knows its settings/run signal uses
/// [`with_summarization_retry_policy`] instead.
pub async fn with_summarization_retry<F, T>(observer: SummarizationRetryObserver, future: F) -> T
where
    F: std::future::Future<Output = T>,
{
    SUMMARIZATION_RETRY_OBSERVER
        .scope(
            observer,
            SUMMARIZATION_RETRY_POLICY.scope(
                Some(pir_ai_types::util::AgentRetryPolicy::default()),
                SUMMARIZATION_RETRY_SIGNAL.scope(None, future),
            ),
        )
        .await
}

/// [`with_summarization_retry`] with the session's agent retry policy and the
/// run's abort signal (upstream `completeSummarization`'s
/// `retryAssistantCall(..., this._retryPolicy(), this._retrySignal)`).
///
/// `policy: None` means the retry settings are disabled: the summarizer gets
/// exactly one attempt, like the agent loop's own disabled policy. `signal`
/// cancels a backoff sleep as soon as the run aborts.
pub async fn with_summarization_retry_policy<F, T>(
    observer: SummarizationRetryObserver,
    policy: Option<pir_ai_types::util::AgentRetryPolicy>,
    signal: Option<pir_ai_types::AbortSignal>,
    future: F,
) -> T
where
    F: std::future::Future<Output = T>,
{
    SUMMARIZATION_RETRY_OBSERVER
        .scope(
            observer,
            SUMMARIZATION_RETRY_POLICY
                .scope(policy, SUMMARIZATION_RETRY_SIGNAL.scope(signal, future)),
        )
        .await
}

tokio::task_local! {
    /// Cumulative usage burned by the summarizer calls of ONE compaction
    /// attempt. A failed attempt returns no `CompactionResult`, so without
    /// this sink the tokens already billed for the chunks that succeeded are
    /// lost from session accounting (ACC3-002). The host installs a fresh sink
    /// around the attempt, snapshots it, and persists a `usage` entry when the
    /// attempt fails.
    static SUMMARIZATION_USAGE_SINK: Arc<std::sync::Mutex<Usage>>;
}

/// A fresh, empty summarizer-usage sink for one compaction attempt.
pub fn summarization_usage_sink() -> Arc<std::sync::Mutex<Usage>> {
    Arc::new(std::sync::Mutex::new(Usage::default()))
}

/// Scope `future` with `sink` as the summarizer-usage accumulator.
pub async fn with_summarization_usage_sink<F, T>(sink: Arc<std::sync::Mutex<Usage>>, future: F) -> T
where
    F: std::future::Future<Output = T>,
{
    SUMMARIZATION_USAGE_SINK.scope(sink, future).await
}

/// Cumulative usage recorded in `sink` so far (zero when nothing ran).
pub fn summarization_usage_total(sink: &Arc<std::sync::Mutex<Usage>>) -> Usage {
    sink.lock().map(|usage| *usage).unwrap_or_default()
}

/// Add one completed summarizer call's usage to the installed sink (no-op for
/// a standalone compaction with no host sink).
fn report_summarization_usage(usage: Usage) {
    let _ = SUMMARIZATION_USAGE_SINK.try_with(|sink| {
        if let Ok(mut total) = sink.lock() {
            total.saturating_add_assign(&usage);
        }
    });
}

/// Re-exported from `pir_ai_types`: the result type stays available when the
/// compaction algorithms are compiled out (an `AgentSession` host reports its
/// shape either way).
pub use pir_ai_types::CompactionResult;

// ============================================================================
// File operation tracking (upstream `compaction/utils.ts`)
// ============================================================================

/// File paths extracted from `read`/`write`/`edit` tool calls in the
/// summarized span (upstream `FileOperations` sets).
#[derive(Debug, Default, Clone)]
pub struct FileOperations {
    /// Files only read (never written/edited). `pub` because the moved crate
    /// boundary cannot see private fields and `pir-session`'s branch
    /// summarization carries a prior summary's details across the seam.
    pub read: std::collections::BTreeSet<String>,
    pub written: std::collections::BTreeSet<String>,
    pub edited: std::collections::BTreeSet<String>,
}

impl FileOperations {
    /// Record a file read by a prior branch summary (cross-crate callers use
    /// the accessor instead of reaching into the private sets).
    pub fn insert_read(&mut self, path: String) {
        self.read.insert(path);
    }

    /// Record a file modified by a prior branch summary. Modified files go
    /// into `edited` for deduplication (upstream adds to `edited` only).
    pub fn insert_edited(&mut self, path: String) {
        self.edited.insert(path);
    }
}

/// Extract file operations from tool calls in assistant messages, and from
/// the nested calls recorded on a tool result (upstream
/// `extractFileOpsFromMessage`). Codemode calls arrive in the tool result's
/// `details.nestedCalls.calls` array; read defensively.
pub fn extract_file_ops_from_messages(messages: &[Message], ops: &mut FileOperations) {
    for message in messages {
        extract_file_ops_from_message(message, ops);
    }
}

fn add_file_op(tool_name: &str, args: Option<&JsonValue>, ops: &mut FileOperations) {
    let Some(path) = args
        .and_then(|args| args.get("path"))
        .and_then(JsonValue::as_str)
    else {
        return;
    };
    if path.is_empty() {
        return;
    }
    match tool_name {
        "read" => {
            ops.read.insert(path.to_owned());
        }
        "write" => {
            ops.written.insert(path.to_owned());
        }
        "edit" => {
            ops.edited.insert(path.to_owned());
        }
        _ => {}
    }
}

/// Carry the previous compaction's file tracking into the next one (upstream
/// `extractFileOperations`: only pi-generated details, i.e. `!fromHook`).
pub fn carry_previous_file_ops(details: Option<&JsonValue>, ops: &mut FileOperations) {
    let Some(details) = details else {
        return;
    };
    if let Some(read) = details.get("readFiles").and_then(JsonValue::as_array) {
        for path in read.iter().filter_map(JsonValue::as_str) {
            ops.read.insert(path.to_owned());
        }
    }
    if let Some(modified) = details.get("modifiedFiles").and_then(JsonValue::as_array) {
        for path in modified.iter().filter_map(JsonValue::as_str) {
            ops.edited.insert(path.to_owned());
        }
    }
}

/// Compute the final summary lists (upstream `computeFileLists`): modified =
/// edited ∪ written; read-only = read − modified. Both sorted.
pub fn compute_file_lists(ops: &FileOperations) -> (Vec<String>, Vec<String>) {
    let modified: Vec<String> = ops
        .edited
        .union(&ops.written)
        .cloned()
        .collect::<std::collections::BTreeSet<String>>()
        .into_iter()
        .collect();
    let read_only: Vec<String> = ops
        .read
        .iter()
        .filter(|path| !ops.edited.contains(*path) && !ops.written.contains(*path))
        .cloned()
        .collect();
    (read_only, modified)
}

/// Format the file-operation sections appended to the summary (upstream
/// `formatFileOperations`): `<read-files>` / `<modified-files>` XML tags.
pub fn format_file_operations(read_files: &[String], modified_files: &[String]) -> String {
    let mut sections: Vec<String> = Vec::new();
    if !read_files.is_empty() {
        sections.push(format!(
            "<read-files>\n{}\n</read-files>",
            read_files.join("\n")
        ));
    }
    if !modified_files.is_empty() {
        sections.push(format!(
            "<modified-files>\n{}\n</modified-files>",
            modified_files.join("\n")
        ));
    }
    if sections.is_empty() {
        String::new()
    } else {
        format!("\n\n{}", sections.join("\n\n"))
    }
}

// ============================================================================
// Conversation serialization
// ============================================================================

/// Text of the text blocks of a content list joined with `\n` (upstream
/// `contentText`).
fn content_text(content: &[ContentBlock]) -> String {
    content
        .iter()
        .filter_map(|block| match block {
            ContentBlock::Text(text) => Some(text.text.as_str()),
            _ => None,
        })
        .collect::<Vec<_>>()
        .join("\n")
}

/// Character length of [`content_text`] WITHOUT building the joined string —
/// the weight path only needs the count, never a copy of the message text.
fn content_text_chars(content: &[ContentBlock]) -> usize {
    let mut chars = 0usize;
    let mut blocks = 0usize;
    for block in content {
        if let ContentBlock::Text(text) = block {
            chars = chars.saturating_add(text.text.chars().count());
            blocks += 1;
        }
    }
    if blocks == 0 {
        0
    } else {
        chars + blocks - 1
    }
}

/// Write at most `max_chars` characters of [`content_text`] into `out` and
/// return the FULL joined length in characters. The part beyond `max_chars`
/// is counted but never materialized: a multi-megabyte tool result that the
/// serializer truncates to 2000 characters must not be copied whole first.
fn write_content_text_limited(
    out: &mut String,
    content: &[ContentBlock],
    max_chars: usize,
) -> usize {
    let mut total = 0usize;
    let mut written = 0usize;
    let mut first = true;
    for block in content {
        let ContentBlock::Text(text) = block else {
            continue;
        };
        if !first {
            total += 1;
            if written < max_chars {
                out.push('\n');
                written += 1;
            }
        }
        first = false;
        total = total.saturating_add(text.text.chars().count());
        if written < max_chars {
            let mut utf8 = [0u8; 4];
            for ch in text.text.chars() {
                if written >= max_chars {
                    break;
                }
                out.push_str(ch.encode_utf8(&mut utf8));
                written += 1;
            }
        }
    }
    total
}

/// Decimal digit count of `value` (for the truncation marker's length).
fn decimal_digits(value: usize) -> usize {
    let mut digits = 1usize;
    let mut remaining = value;
    while remaining >= 10 {
        remaining /= 10;
        digits += 1;
    }
    digits
}

/// Character length of [`prompts::truncate_for_summary`]'s result for a text
/// of `total_chars` characters, without building the truncated text.
fn truncated_summary_chars(total_chars: usize, max_chars: usize) -> usize {
    if total_chars <= max_chars {
        return total_chars;
    }
    // "\n\n[... " + decimal digits + " more characters truncated]"
    max_chars + 2 + 5 + decimal_digits(total_chars - max_chars) + 27
}

/// `(serialized characters, part count)` of ONE message under the exact
/// [`serialize_message_parts`] rule, without materializing any text. The
/// chunk splitter and the streaming chunker weigh every message with this
/// (their peak must be one message, not the span), so it must stay
/// byte-for-byte equivalent to the serializer — a unit test pins that.
pub fn message_parts_chars(message: &Message) -> (usize, usize) {
    match message {
        Message::User(user) => {
            let content = content_text_chars(&user.content);
            if content == 0 {
                (0, 0)
            } else {
                // "[User]: "
                (8 + content, 1)
            }
        }
        Message::Assistant(assistant) => {
            let mut text_chars = 0usize;
            let mut text_blocks = 0usize;
            let mut tool_calls_chars = 0usize;
            let mut tool_calls = 0usize;
            for block in &assistant.content {
                match block {
                    ContentBlock::Text(text) => {
                        text_chars = text_chars.saturating_add(text.text.chars().count());
                        text_blocks += 1;
                    }
                    ContentBlock::ToolCall(call) => {
                        let mut args_chars = 0usize;
                        let mut args = 0usize;
                        for (key, value) in &call.arguments {
                            let json = serde_json::to_string(value).unwrap_or_default();
                            args_chars = args_chars
                                .saturating_add(key.chars().count() + 1 + json.chars().count());
                            args += 1;
                        }
                        if args > 0 {
                            args_chars = args_chars.saturating_add(2 * (args - 1));
                        }
                        // "name(" + args + ")"
                        tool_calls_chars = tool_calls_chars
                            .saturating_add(call.name.chars().count() + 2 + args_chars);
                        tool_calls += 1;
                    }
                    _ => {}
                }
            }
            let mut chars = 0usize;
            let mut parts = 0usize;
            if text_blocks > 0 {
                // "[Assistant]: " + the joined text blocks (empty blocks still
                // contribute their "\n" separators).
                chars = chars.saturating_add(13 + text_chars + text_blocks - 1);
                parts += 1;
            }
            if tool_calls > 0 {
                chars = chars.saturating_add(
                    // "[Assistant tool calls]: " + calls joined with "; "
                    24 + tool_calls_chars + 2 * (tool_calls - 1),
                );
                parts += 1;
            }
            (chars, parts)
        }
        Message::ToolResult(result) => {
            let total = content_text_chars(&result.content);
            if total == 0 {
                (0, 0)
            } else {
                // "[Tool result]: " + the truncated text
                (
                    15 + truncated_summary_chars(total, prompts::TOOL_RESULT_MAX_CHARS),
                    1,
                )
            }
        }
        Message::System(_) | Message::Developer(_) => (0, 0),
    }
}

/// Quarter-token weight of one message's serialized form — the exact same
/// labels/truncation rules as [`message_parts_chars`], but every text run is
/// weighted by the shared Unicode-aware estimator (CJK 4 units/char, ASCII 1
/// unit/char, emoji 8). Chunking therefore budgets in TOKENS, not raw chars.
pub fn message_parts_weight_units(message: &Message) -> (u64, usize) {
    match message {
        Message::User(user) => {
            let chars = content_text_chars(&user.content);
            if chars == 0 {
                (0, 0)
            } else {
                (8 + content_text_units(&user.content), 1)
            }
        }
        Message::Assistant(assistant) => {
            let mut text_units = 0u64;
            let mut text_blocks = 0usize;
            let mut tool_calls_units = 0u64;
            let mut tool_calls = 0usize;
            for block in &assistant.content {
                match block {
                    ContentBlock::Text(text) => {
                        text_units = text_units.saturating_add(text_token_units(&text.text));
                        text_blocks += 1;
                    }
                    ContentBlock::ToolCall(call) => {
                        let mut args_units = 0u64;
                        let mut args = 0usize;
                        for (key, value) in &call.arguments {
                            let json = serde_json::to_string(value).unwrap_or_default();
                            args_units = args_units.saturating_add(
                                text_token_units(key) + 1 + text_token_units(&json),
                            );
                            args += 1;
                        }
                        if args > 0 {
                            args_units = args_units.saturating_add(2 * (args as u64 - 1));
                        }
                        tool_calls_units = tool_calls_units
                            .saturating_add(text_token_units(&call.name) + 2 + args_units);
                        tool_calls += 1;
                    }
                    _ => {}
                }
            }
            let mut units = 0u64;
            let mut parts = 0usize;
            if text_blocks > 0 {
                units = units.saturating_add(13 + text_units + text_blocks as u64 - 1);
                parts += 1;
            }
            if tool_calls > 0 {
                units = units.saturating_add(24 + tool_calls_units + 2 * (tool_calls as u64 - 1));
                parts += 1;
            }
            (units, parts)
        }
        Message::ToolResult(result) => {
            let total_chars = content_text_chars(&result.content);
            if total_chars == 0 {
                (0, 0)
            } else {
                (
                    15 + content_text_units_truncated(
                        &result.content,
                        prompts::TOOL_RESULT_MAX_CHARS,
                    ),
                    1,
                )
            }
        }
        Message::System(_) | Message::Developer(_) => (0, 0),
    }
}

/// Quarter-token weight of joined text content (without materializing it).
fn content_text_units(content: &[ContentBlock]) -> u64 {
    let mut units = 0u64;
    let mut blocks = 0usize;
    for block in content {
        if let ContentBlock::Text(text) = block {
            units = units.saturating_add(text_token_units(&text.text));
            blocks += 1;
        }
    }
    if blocks == 0 {
        0
    } else {
        units.saturating_add(blocks as u64 - 1)
    }
}

/// Weight of [`content_text`] after the serializer truncates it to
/// `max_chars` characters (the "[... N more characters truncated]" marker is
/// accounted for in ASCII units).
fn content_text_units_truncated(content: &[ContentBlock], max_chars: usize) -> u64 {
    let total_chars = content_text_chars(content);
    if total_chars <= max_chars {
        return content_text_units(content);
    }
    let mut remaining = max_chars;
    let mut units = 0u64;
    let mut blocks = 0usize;
    for block in content {
        let ContentBlock::Text(text) = block else {
            continue;
        };
        if blocks > 0 && remaining > 0 {
            // The joined "\n" separator between blocks.
            units = units.saturating_add(1);
            remaining = remaining.saturating_sub(1);
        }
        blocks += 1;
        if remaining == 0 {
            break;
        }
        let mut taken = 0usize;
        for ch in text.text.chars() {
            if taken >= remaining {
                break;
            }
            units = units.saturating_add(crate::algorithm::char_token_units(ch));
            taken += 1;
        }
        remaining = remaining.saturating_sub(taken);
        if remaining == 0 {
            break;
        }
    }
    units.saturating_add(truncated_summary_chars(total_chars, max_chars) as u64 - max_chars as u64)
}

/// Serialize ONE message into the part(s) [`serialize_conversation`] would
/// contribute for it (empty when the message contributes nothing: system and
/// developer messages, empty content, ...). A message that carries both
/// visible text and tool calls contributes TWO parts, exactly like upstream's
/// two independent `parts.push` calls. This is the single per-message
/// formatting rule the whole module shares — the conversation serializer, the
/// chunk splitter's exact weights, and the capped chunk serializer all call
/// it, so they can never drift apart.
pub fn serialize_message_parts(message: &Message) -> Vec<String> {
    match message {
        Message::User(user) => {
            let content = content_text(&user.content);
            if content.is_empty() {
                Vec::new()
            } else {
                vec![format!("[User]: {content}")]
            }
        }
        Message::Assistant(assistant) => {
            use std::fmt::Write as _;

            let has_text = assistant
                .content
                .iter()
                .any(|block| matches!(block, ContentBlock::Text(_)));
            // One `content_text` for the whole message (the old shape scanned
            // the blocks once for `any` and again inside `content_text`).
            let text = if has_text {
                content_text(&assistant.content)
            } else {
                String::new()
            };
            let mut tool_calls: Vec<String> = Vec::new();
            for block in &assistant.content {
                let ContentBlock::ToolCall(call) = block else {
                    continue;
                };
                let mut args = String::new();
                for (index, (key, value)) in call.arguments.iter().enumerate() {
                    if index > 0 {
                        args.push_str(", ");
                    }
                    let _ = write!(args, "{key}=");
                    args.push_str(&serde_json::to_string(value).unwrap_or_default());
                }
                tool_calls.push(format!("{}({args})", call.name));
            }

            let mut parts: Vec<String> = Vec::new();
            if has_text {
                parts.push(format!("[Assistant]: {text}"));
            }
            if !tool_calls.is_empty() {
                parts.push(format!("[Assistant tool calls]: {}", tool_calls.join("; ")));
            }
            parts
        }
        Message::ToolResult(result) => {
            // Build the (possibly truncated) text directly: the old shape
            // materialized the WHOLE tool result through `content_text` just
            // to keep its first 2000 characters.
            let mut truncated = String::new();
            let total = write_content_text_limited(
                &mut truncated,
                &result.content,
                prompts::TOOL_RESULT_MAX_CHARS,
            );
            if total == 0 {
                Vec::new()
            } else {
                if total > prompts::TOOL_RESULT_MAX_CHARS {
                    use std::fmt::Write as _;
                    let _ = write!(
                        truncated,
                        "\n\n[... {} more characters truncated]",
                        total - prompts::TOOL_RESULT_MAX_CHARS
                    );
                }
                vec![format!("[Tool result]: {truncated}")]
            }
        }
        Message::System(_) | Message::Developer(_) => Vec::new(),
    }
}

/// Serialize messages to text for summarization so the model doesn't try to
/// continue the conversation (upstream `serializeConversation`).  Tool results
/// are truncated to keep the summarization request within reasonable token
/// budgets.
///
/// Thinking is omitted (upstream #10842's companion change, `15e7bdc14`):
/// providers return summaries of the real reasoning, and replayed thinking is
/// often not part of the model's live context (a block that does not match its
/// request is dropped), so including it could make the summarization request
/// larger than the context it summarizes. Visible text, tool calls, and tool
/// results record what happened.
pub fn serialize_conversation(messages: &[Message]) -> String {
    serialize_conversation_over(messages)
}

/// [`serialize_conversation`] over any borrowed [`MessageSequence`] (a plain
/// message slice, a slice of message references, or a projection's virtual
/// concatenation) — the single serializer, so a span that lives as references
/// is serialized exactly like an owned one.
pub fn serialize_conversation_over<M: MessageSequence + ?Sized>(messages: &M) -> String {
    // One output buffer: the old shape collected every part into a `Vec`
    // (one allocation per part) and `join`ed it into a SECOND full-sized
    // string, doubling the peak for a transcript-sized span.
    let mut out = String::new();
    let mut first = true;
    for index in 0..messages.message_count() {
        for part in serialize_message_parts(messages.message_at(index)) {
            if !first {
                out.push_str("\n\n");
            }
            first = false;
            out.push_str(&part);
        }
    }
    out
}

/// Serialize ONE chunk for the summarizer prompt. A normal chunk serializes
/// exactly like [`serialize_conversation`] (the splitter guarantees it is
/// within the cap); an indivisible message that alone exceeds the cap is
/// truncated with the standard "[... N more characters truncated]" marker, in
/// message order, so the request can never exceed the budget.
/// [`write_chunk`] into a REUSED buffer: the streaming chunker keeps one
/// chunk buffer for the whole run, so a 247-chunk span does not allocate a
/// fresh chunk-sized string per call. Byte-identical to the allocating twin.
pub fn write_chunk<M: MessageSequence + ?Sized>(
    out: &mut String,
    messages: &M,
    chunk: &chunking::SummarizationChunk,
    max_chars: usize,
) {
    let mut first = out.is_empty();
    write_chunk_body(out, messages, chunk, max_chars, &mut first);
}

/// [`write_chunk`] for a destination that ALREADY carries the prompt's
/// framing prefix: the chunk's first part must not be preceded by the
/// message separator (`out.is_empty()` would be the wrong test).
fn write_chunk_prefixed<M: MessageSequence + ?Sized>(
    out: &mut String,
    messages: &M,
    chunk: &chunking::SummarizationChunk,
    max_chars: usize,
) {
    let mut first = true;
    write_chunk_body(out, messages, chunk, max_chars, &mut first);
}

fn write_chunk_body<M: MessageSequence + ?Sized>(
    out: &mut String,
    messages: &M,
    chunk: &chunking::SummarizationChunk,
    max_units: usize,
    first: &mut bool,
) {
    let len = messages.message_count();
    let start = chunk.start.min(len);
    let end = chunk.end.min(len);
    if !chunk.oversize {
        for index in start..end {
            for part in serialize_message_parts(messages.message_at(index)) {
                if !*first {
                    out.push_str("\n\n");
                }
                *first = false;
                out.push_str(&part);
            }
        }
        return;
    }
    tracing::warn!(
        oversize_units = chunk.weight_units,
        cap_units = max_units,
        // Common-case phrasing: for ASCII one unit is one character.
        oversize_chars = chunk.chars,
        cap_chars = max_units,
        "a single message exceeds the summarizer chunk budget; truncating it for the summary          (the session keeps the full message)"
    );
    let mut used_units = 0u64;
    for index in start..end {
        for part in serialize_message_parts(messages.message_at(index)) {
            if !*first {
                out.push_str("\n\n");
                used_units += 2;
            }
            *first = false;
            let part_units = text_token_units(&part);
            if used_units + part_units > max_units as u64 {
                let remaining = (max_units as u64).saturating_sub(used_units);
                if remaining > 0 {
                    out.push_str(&truncate_for_summary_units(&part, remaining));
                }
                return;
            }
            used_units += part_units;
            out.push_str(&part);
        }
    }
}

/// [`prompts::truncate_for_summary`] measured in quarter-token units rather
/// than characters. Used only for an indivisible oversize message: its
/// serialized part is cut where the SAME Unicode-aware estimator says the
/// budget is exhausted, so a CJK message cannot smuggle four times its token
/// budget through a character-based truncation.
fn truncate_for_summary_units(text: &str, max_units: u64) -> String {
    if text_token_units(text) <= max_units {
        return text.to_string();
    }
    // Reserve room for the "[... N more characters truncated]" marker.
    let reserve = 64u64.min(max_units.saturating_sub(1));
    let prefix_budget = max_units.saturating_sub(reserve);
    let mut used = 0u64;
    let mut prefix = String::new();
    let mut prefix_chars = 0usize;
    for ch in text.chars() {
        let units = crate::algorithm::char_token_units(ch);
        if used + units > prefix_budget {
            break;
        }
        used += units;
        prefix.push(ch);
        prefix_chars += 1;
    }
    let truncated_chars = text.chars().count().saturating_sub(prefix_chars);
    format!(
        "{}{}",
        prefix,
        pir_ai_types::text::truncated_chars_marker(truncated_chars)
    )
}

// ============================================================================
// Summarization
// ============================================================================

/// Returns an error message when a summarization response cannot safely be
/// persisted.  A length stop contains partial text and must not become a
/// session checkpoint (upstream `getSummarizationFailure`).
fn summarization_failure(response: &AssistantMessage, label: &str) -> Option<String> {
    match response.stop_reason {
        StopReason::Error => Some(format!(
            "{label} failed: {}",
            response.error_message.as_deref().unwrap_or("Unknown error")
        )),
        StopReason::Length => Some(format!(
            "{label} failed: generation hit the token cap and the summary is incomplete"
        )),
        _ => None,
    }
}

/// Build the summarizer prompt into a REUSED buffer: the streaming chunker
/// keeps one prompt buffer for the whole run, so a 247-chunk span does not
/// allocate (and retain) a fresh chunk-sized string per call.
pub fn write_summarization_prompt(
    out: &mut String,
    conversation_text: &str,
    previous_summary: Option<&str>,
    custom_instructions: Option<&str>,
) {
    write_summarization_prompt_parts(
        out,
        |out| out.push_str(conversation_text),
        previous_summary,
        custom_instructions,
    );
}

/// [`write_summarization_prompt`] whose conversation body is WRITTEN by
/// `write_conversation` directly into the prompt buffer. The single-call
/// compaction path uses this to serialize the chunk straight into the prompt:
/// the previous shape built the chunk text, copied it into the prompt, and
/// copied the prompt again into the request (three full copies of the
/// largest string in the run).
fn write_summarization_prompt_parts<F>(
    out: &mut String,
    write_conversation: F,
    previous_summary: Option<&str>,
    custom_instructions: Option<&str>,
) where
    F: FnOnce(&mut String),
{
    out.push_str("<conversation>\n");
    write_conversation(out);
    out.push_str("\n</conversation>\n\n");
    if let Some(previous) = previous_summary {
        out.push_str("<previous-summary>\n");
        out.push_str(previous);
        out.push_str("\n</previous-summary>\n\n");
    }
    if previous_summary.is_some() {
        out.push_str(&prompts::update_summarization_prompt());
    } else {
        out.push_str(prompts::SUMMARIZATION_PROMPT);
    }
    if let Some(instructions) = custom_instructions {
        out.push_str("\n\nAdditional focus: ");
        out.push_str(instructions);
    }
}

/// Write the turn-prefix summarizer prompt (upstream
/// `generateTurnPrefixSummary`, compaction.ts:1078-1081): `# Conversation` +
/// `# Instructions` framing around the checkpoint prompt, plus the
/// `Additional focus:` suffix when custom instructions are present.
fn write_turn_prefix_prompt_parts<F>(
    out: &mut String,
    write_conversation: F,
    custom_instructions: Option<&str>,
) where
    F: FnOnce(&mut String),
{
    out.push_str("# Conversation\n");
    write_conversation(out);
    out.push_str("\n\n# Instructions\n");
    out.push_str(prompts::TURN_PREFIX_SUMMARIZATION_PROMPT);
    if let Some(instructions) = custom_instructions {
        out.push_str("\n\nAdditional focus: ");
        out.push_str(instructions);
    }
}

/// The model's own output limit (`0` = no model cap; the provider layer keeps
/// its default). Summarization requests carry no fixed cap: the provider sizes
/// output from the actual request, as for normal turns (upstream #11036).
///
/// `_reserve_tokens` is unused and kept for existing callers; `reserveTokens`
/// now only controls when compaction starts.
pub fn summarization_max_tokens(_reserve_tokens: u64, model: &Model) -> u64 {
    model.max_tokens
}

/// The model's own output limit for the turn-prefix summarizer call (`0` = no
/// model cap). Upstream removed the smaller reserve-fraction budget: the
/// provider sizes output from the actual request (upstream #11036).
///
/// `_reserve_tokens` is unused and kept for existing callers.
pub fn turn_prefix_max_tokens(_reserve_tokens: u64, model: &Model) -> u64 {
    model.max_tokens
}

/// The summarizer request context. It TAKES ownership of the prompt text
/// (the chunked runners build the prompt in one reusable buffer): the
/// request's message owns the string instead of holding a copy of it.
pub fn summarizer_context_owned(prompt_text: String) -> Context {
    Context {
        system_prompt: Some(prompts::SUMMARIZATION_SYSTEM_PROMPT.to_string()),
        messages: vec![user_text_message_owned(prompt_text, now_ms())],
        tools: None,
    }
}

/// The output budget the provider dispatch must be able to leave for one
/// summarizer request: the model's own cap, never below
/// [`chunking::MIN_SUMMARY_OUTPUT_TOKENS`] unless the model declares a
/// smaller one.
fn summarizer_output_floor(max_tokens: u64) -> u64 {
    max_tokens.clamp(1, chunking::MIN_SUMMARY_OUTPUT_TOKENS)
}

/// `Some(reason)` when the provider layer would clamp this summarizer
/// request's `max_tokens` below a usable summary budget — the
/// `max_completion_tokens: 1` failure NEW-COMPACTION-SUMMARIZER-CLAMP
/// observed. The caller reports a clear error instead of sending a request
/// that can only return an empty/length-truncated summary.
///
/// The room arithmetic mirrors
/// `ai::provider::telemetry::clamp_max_tokens_to_context` (upstream
/// `clampMaxTokensToContext`); `pir-session` cannot depend on the engine
/// crate, so the constants live in [`chunking`] and are kept in sync there.
pub fn summarizer_request_window_error_for(
    context_window: u64,
    max_tokens: u64,
    context: &Context,
) -> Option<String> {
    if context_window == 0 {
        return None;
    }
    let input = estimate_request_context_tokens(context).tokens;
    // Same margins as `telemetry`: max(4096, 15% of the input), then the
    // MIN_OUTPUT_WITH_RATIO_MARGIN branch caps the room at 32768 computed
    // from the fixed margin alone.
    let ratio_margin = (input as f64 * 0.15).ceil() as u64;
    let margin = chunking::SUMMARIZER_CONTEXT_SAFETY_TOKENS.max(ratio_margin);
    let mut room = context_window.saturating_sub(input).saturating_sub(margin);
    if room < 32_768 {
        room = 32_768.min(
            context_window
                .saturating_sub(input)
                .saturating_sub(chunking::SUMMARIZER_CONTEXT_SAFETY_TOKENS),
        );
    }
    let floor = summarizer_output_floor(max_tokens);
    (room < floor).then(|| {
        format!(
            "the summarizer request leaves {room} output token(s), below the {floor}-token \
             summary budget (input ~{input}, window {context_window}, {} context safety \
             margin); lower compaction.reserveTokens/keepRecentTokens or use a model with a \
             larger context window",
            chunking::SUMMARIZER_CONTEXT_SAFETY_TOKENS
        )
    })
}

/// [`summarizer_request_window_error_for`] for a whole [`Model`].
fn summarizer_request_window_error(model: &Model, context: &Context) -> Option<String> {
    summarizer_request_window_error_for(model.context_window, model.max_tokens, context)
}

/// Validate a summarizer response and extract its text (upstream
/// `getSummarizationFailure` + tool-call guard).
pub fn summarizer_output(
    response: AssistantMessage,
    label: &str,
) -> Result<(String, Usage), String> {
    if let Some(failure) = summarization_failure(&response, label) {
        return Err(failure);
    }
    if response
        .content
        .iter()
        .any(|block| matches!(block, ContentBlock::ToolCall(_)))
    {
        return Err(format!("{label} attempted to call a tool"));
    }
    let text = content_text(&response.content);
    Ok((text, response.usage))
}

/// Which framing prompt a summarization run opens with (the chunked runner
/// distinguishes the history checkpoint from the split-turn checkpoint).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SummarizationStyle {
    /// History summarizer: `<conversation>` framing + [`prompts::SUMMARIZATION_PROMPT`]
    /// (upstream `generateSummaryWithUsage`).
    History,
    /// Turn-prefix summarizer: `# Conversation` / `# Instructions` framing +
    /// [`prompts::TURN_PREFIX_SUMMARIZATION_PROMPT`]
    /// (upstream `generateTurnPrefixSummary`).
    TurnPrefix,
}

impl SummarizationStyle {
    /// The response guard label ("Summarization" / "Turn prefix
    /// summarization") — the exact strings upstream callers/tests pin.
    pub fn label(self) -> &'static str {
        match self {
            Self::History => "Summarization",
            Self::TurnPrefix => "Turn prefix summarization",
        }
    }
}

/// The prompt framing of one summarization run — [`SummarizationStyle`] plus
/// the branch summarizer's instruction prompt (which upstream builds from
/// `BRANCH_SUMMARY_PROMPT` / extension-supplied replacement instructions
/// before the call).
#[derive(Debug, Clone, Copy)]
pub enum SpanFraming<'a> {
    History,
    TurnPrefix,
    /// Branch summarizer: `<conversation>` framing followed by the resolved
    /// instruction text (upstream `generateBranchSummary`).
    Branch {
        instructions: &'a str,
    },
}

impl SpanFraming<'_> {
    pub fn label(self) -> &'static str {
        match self {
            Self::History => SummarizationStyle::History.label(),
            Self::TurnPrefix => SummarizationStyle::TurnPrefix.label(),
            Self::Branch { .. } => "Branch summarization",
        }
    }

    /// The prompt for chunk 0 (the style's own framing), built into a REUSED
    /// buffer (the streaming chunker's shape).
    pub fn write_opening_prompt(
        self,
        out: &mut String,
        conversation_text: &str,
        previous_summary: Option<&str>,
        custom_instructions: Option<&str>,
    ) {
        self.write_opening_prompt_parts(
            out,
            |out| out.push_str(conversation_text),
            previous_summary,
            custom_instructions,
        );
    }

    /// [`Self::write_opening_prompt`] with the conversation body written
    /// straight into the prompt buffer — no intermediate chunk string.
    pub fn write_opening_prompt_for_chunk<M: MessageSequence + ?Sized>(
        self,
        out: &mut String,
        messages: &M,
        chunk: &chunking::SummarizationChunk,
        max_chars: usize,
        previous_summary: Option<&str>,
        custom_instructions: Option<&str>,
    ) {
        self.write_opening_prompt_parts(
            out,
            |out| write_chunk_prefixed(out, messages, chunk, max_chars),
            previous_summary,
            custom_instructions,
        );
    }

    fn write_opening_prompt_parts<F>(
        self,
        out: &mut String,
        write_conversation: F,
        previous_summary: Option<&str>,
        custom_instructions: Option<&str>,
    ) where
        F: FnOnce(&mut String),
    {
        match self {
            Self::History => write_summarization_prompt_parts(
                out,
                write_conversation,
                previous_summary,
                custom_instructions,
            ),
            Self::TurnPrefix => {
                write_turn_prefix_prompt_parts(out, write_conversation, custom_instructions);
            }
            Self::Branch { instructions } => {
                out.push_str("<conversation>\n");
                write_conversation(out);
                out.push_str("\n</conversation>\n\n");
                out.push_str(instructions);
            }
        }
    }

    /// The prompt for every later chunk: the "update" framing folds the chunk
    /// into the running summary, built into a REUSED buffer.
    pub fn write_folding_prompt(
        self,
        out: &mut String,
        conversation_text: &str,
        running: Option<&str>,
        custom_instructions: Option<&str>,
    ) {
        write_summarization_prompt(out, conversation_text, running, custom_instructions)
    }

    /// [`Self::write_folding_prompt`] with the conversation body written
    /// straight into the prompt buffer.
    pub fn write_folding_prompt_for_chunk<M: MessageSequence + ?Sized>(
        self,
        out: &mut String,
        messages: &M,
        chunk: &chunking::SummarizationChunk,
        max_chars: usize,
        running: Option<&str>,
        custom_instructions: Option<&str>,
    ) {
        let _ = self;
        write_summarization_prompt_parts(
            out,
            |out| write_chunk_prefixed(out, messages, chunk, max_chars),
            running,
            custom_instructions,
        );
    }

    /// Whether an `Aborted` terminal response is a terminal outcome for this
    /// framing (upstream checks it first only in the branch summarizer).
    pub fn abort_is_terminal(self) -> bool {
        matches!(self, Self::Branch { .. })
    }
}

/// Summarize a message span with the model, **chunking it when it does not fit
/// the context window** (pir extension; upstream always sends one call).
///
/// - A span that fits the per-chunk budget is summarized in ONE call whose
///   prompt is byte-identical to the upstream single-call prompt (the chunked
///   path is invisible).
/// - An oversized span is split by [`chunking::split_summarization_chunks`]
///   into turn-aligned chunks; chunk `0` opens with the style's prompt (and
///   the previous summary, when there is one) and every later chunk folds into
///   the running summary through the existing "update" prompt — the same
///   prompt upstream uses to fold new messages into an existing summary. The
///   result is ONE consolidated summary in the upstream format; the call count
///   is the chunk count (the last chunk's call is the merge).
/// - A chunk failure aborts the whole run with the underlying error and no
///   partial summary: the caller keeps the original context and persists no
///   checkpoint (the same honest degradation as a failed single call).
/// - Usage is summed over the calls so the compaction entry reports the whole
///   summarization cost.
///
/// The span is a borrowed [`MessageSequence`], so a huge span living as
/// references is never cloned for the call.
pub async fn summarize_messages_chunked_span<M: MessageSequence + ?Sized>(
    messages: &M,
    previous_summary: Option<&str>,
    custom_instructions: Option<&str>,
    style: SummarizationStyle,
    model: &Model,
    config: &CompactionConfig,
    complete: Arc<CompleteFn>,
) -> Result<(String, Usage), String> {
    let framing = match style {
        SummarizationStyle::History => SpanFraming::History,
        SummarizationStyle::TurnPrefix => SpanFraming::TurnPrefix,
    };
    summarize_span_chunked(
        messages,
        previous_summary,
        custom_instructions,
        framing,
        model,
        config,
        complete,
    )
    .await
    .map(|summarized| (summarized.text, summarized.usage))
}

/// Outcome of one chunked summarization run.
#[derive(Debug, Clone, PartialEq)]
pub struct SummarizedSpan {
    pub text: String,
    pub usage: Usage,
    /// The model's terminal stop reason was `Aborted` (the `/tree` Esc path):
    /// the partial text must NOT be persisted as a checkpoint (upstream
    /// branch-summarization.ts:355-358 checks this BEFORE the failure guards).
    pub aborted: bool,
}

/// [`summarize_messages_chunked_span`] for the branch summarizer: the same
/// chunked runner with the branch instruction prompt as chunk 0's framing.
pub async fn summarize_branch_span_chunked<M: MessageSequence + ?Sized>(
    messages: &M,
    instructions: &str,
    model: &Model,
    config: &CompactionConfig,
    complete: Arc<CompleteFn>,
) -> Result<SummarizedSpan, String> {
    summarize_span_chunked(
        messages,
        None,
        None,
        SpanFraming::Branch { instructions },
        model,
        config,
        complete,
    )
    .await
}

/// The shared chunked runner (see [`summarize_messages_chunked_span`]).
async fn summarize_span_chunked<M: MessageSequence + ?Sized>(
    messages: &M,
    previous_summary: Option<&str>,
    custom_instructions: Option<&str>,
    framing: SpanFraming<'_>,
    model: &Model,
    config: &CompactionConfig,
    complete: Arc<CompleteFn>,
) -> Result<SummarizedSpan, String> {
    if messages.is_empty() {
        return Err(format!(
            "{} failed: no messages to summarize",
            framing.label()
        ));
    }
    let label = framing.label();
    // A window that cannot hold the summarizer's fixed safety margin, its
    // framing prompt and a usable summary budget would have its
    // `max_completion_tokens` clamped to 1 by the provider layer and could
    // only ever return an empty/length-truncated summary. Fail with a clear
    // message instead of sending a request that cannot succeed.
    if let Some(error) = chunking::summarizer_window_error(model) {
        return Err(format!("{label} failed: {error}"));
    }
    let budget = chunking::summarization_chunk_budget(model, config.reserve_tokens);
    let chunks = chunking::split_summarization_chunks(messages, budget.chars);

    if chunks.len() <= 1 {
        // Upstream single-call path, byte for byte: the one chunk is the whole
        // span (a zero-message span never reaches here). The chunk is
        // serialized straight into the prompt buffer (one allocation), and the
        // prompt is MOVED into the request instead of being cloned.
        let mut prompt_text = String::new();
        match chunks.first() {
            Some(chunk) => framing.write_opening_prompt_for_chunk(
                &mut prompt_text,
                messages,
                chunk,
                budget.chars,
                previous_summary,
                custom_instructions,
            ),
            None => framing.write_opening_prompt(
                &mut prompt_text,
                "",
                previous_summary,
                custom_instructions,
            ),
        }
        tracing::debug!(label, "summarizer call");
        let context = summarizer_context_owned(prompt_text);
        if let Some(error) = summarizer_request_window_error(model, &context) {
            return Err(format!("{label} failed: {error}"));
        }
        let response = complete_summarization_with_retry(&complete, context)
            .await
            .map_err(|error| format!("{label} failed: {error}"))?;
        return finish_summarized(response, label, framing.abort_is_terminal());
    }

    // Chunked path (pir extension): sequential map-with-running-summary. Each
    // request carries one bounded chunk plus the running summary, so no request
    // can exceed the window, and the peak holds one chunk's text at a time.
    // No fixed `maxTokens` is sent: the provider sizes output from the actual
    // request using the model's own limit (upstream #11036).
    tracing::debug!(
        chunks = chunks.len(),
        budget_chars = budget.chars,
        budget_tokens = budget.tokens,
        "chunked summarizer calls (pir extension over the single upstream call)"
    );
    let mut running: Option<String> = previous_summary.map(str::to_owned);
    let mut total_usage: Option<Usage> = None;
    for (index, chunk) in chunks.iter().enumerate() {
        // Serialize the bounded chunk directly into the prompt buffer and move
        // the finished prompt into the request (no chunk string, no clone).
        let mut prompt_text = String::new();
        if index == 0 {
            framing.write_opening_prompt_for_chunk(
                &mut prompt_text,
                messages,
                chunk,
                budget.chars,
                running.as_deref(),
                custom_instructions,
            );
        } else {
            framing.write_folding_prompt_for_chunk(
                &mut prompt_text,
                messages,
                chunk,
                budget.chars,
                running.as_deref(),
                custom_instructions,
            );
        }
        let context = summarizer_context_owned(prompt_text);
        if let Some(error) = summarizer_request_window_error(model, &context) {
            return Err(format!(
                "{label} failed (chunk {}/{}, no checkpoint persisted): {error}",
                index + 1,
                chunks.len()
            ));
        }
        let response = complete_summarization_with_retry(&complete, context)
            .await
            .map_err(|error| {
                format!(
                    "{label} failed (chunk {}/{}, no checkpoint persisted): {error}",
                    index + 1,
                    chunks.len()
                )
            })?;
        let summarized = finish_summarized(response, label, framing.abort_is_terminal())?;
        if summarized.aborted {
            // A cancelled run produces no checkpoint at all (upstream checks
            // the abort outcome before anything else). The ABORTED OUTCOME is
            // reported as such — never as an error — so a multi-chunk span
            // keeps the single-call path's `/tree` Esc semantics
            // (`aborted: true`, leaf and transcript untouched).
            return Ok(SummarizedSpan {
                text: summarized.text,
                usage: total_usage.unwrap_or_default(),
                aborted: true,
            });
        }
        running = Some(summarized.text);
        total_usage = Some(match total_usage {
            Some(accumulated) => combine_usage(accumulated, summarized.usage),
            None => summarized.usage,
        });
    }
    Ok(SummarizedSpan {
        text: running.unwrap_or_default(),
        usage: total_usage.unwrap_or_default(),
        aborted: false,
    })
}

/// Validate one summarizer response and shape it as a [`SummarizedSpan`]
/// (upstream `getSummarizationFailure` + tool-call guard + the aborted flag).
///
/// `abort_is_terminal` marks the styles whose upstream caller checks the
/// abort BEFORE anything else (the branch summarizer); the history/turn-prefix
/// styles keep upstream's behavior of accepting a partial aborted response
/// through the standard failure guards.
pub fn finish_summarized(
    response: AssistantMessage,
    label: &str,
    abort_is_terminal: bool,
) -> Result<SummarizedSpan, String> {
    if abort_is_terminal && matches!(response.stop_reason, StopReason::Aborted) {
        return Ok(SummarizedSpan {
            text: String::new(),
            usage: response.usage,
            aborted: true,
        });
    }
    let (text, usage) = summarizer_output(response, label)?;
    Ok(SummarizedSpan {
        text,
        usage,
        aborted: false,
    })
}

/// [`summarize_messages_chunked_span`] over an owned message slice (the
/// historical public entry point).
pub async fn summarize_messages_chunked(
    messages: &[Message],
    previous_summary: Option<&str>,
    custom_instructions: Option<&str>,
    style: SummarizationStyle,
    model: &Model,
    config: &CompactionConfig,
    complete: Arc<CompleteFn>,
) -> Result<(String, Usage), String> {
    summarize_messages_chunked_span(
        messages,
        previous_summary,
        custom_instructions,
        style,
        model,
        config,
        complete,
    )
    .await
}

pub async fn run_history_summary<M: MessageSequence + ?Sized>(
    messages_to_summarize: &M,
    previous_summary: Option<&str>,
    custom_instructions: Option<&str>,
    model: &Model,
    config: &CompactionConfig,
    complete: Arc<CompleteFn>,
) -> Result<(String, Usage), String> {
    summarize_messages_chunked_span(
        messages_to_summarize,
        previous_summary,
        custom_instructions,
        SummarizationStyle::History,
        model,
        config,
        complete,
    )
    .await
}

pub async fn run_turn_prefix_summary<M: MessageSequence + ?Sized>(
    turn_prefix_messages: &M,
    custom_instructions: Option<&str>,
    model: &Model,
    config: &CompactionConfig,
    complete: Arc<CompleteFn>,
) -> Result<(String, Usage), String> {
    summarize_messages_chunked_span(
        turn_prefix_messages,
        None,
        custom_instructions,
        SummarizationStyle::TurnPrefix,
        model,
        config,
        complete,
    )
    .await
}

/// Shared choke point for every summarization call (upstream
/// `completeSummarization` + `retryAssistantCall`, compaction.ts:619-639):
/// wraps the LLM call in the session's agent retry policy — 3 retries with
/// 2/4/8 s backoff by default, non-retryable errors fail fast, and a backoff
/// sleep is cancelled by the run's abort signal. A dropped summarizer stream
/// therefore no longer fails the whole compaction on one immediate retry.
///
/// The policy comes from the `SUMMARIZATION_RETRY_POLICY` task-local the
/// session installs with [`with_summarization_retry_policy`]; a standalone
/// compaction caller keeps the upstream defaults.
pub async fn complete_summarization_with_retry(
    complete: &Arc<CompleteFn>,
    context: Context,
) -> Result<AssistantMessage, String> {
    // The observer/policy/signal are installed by the session around the whole
    // compaction or branch-summary run (`with_summarization_retry[_policy]`);
    // a standalone compaction caller has none and uses the upstream defaults.
    let observer = SUMMARIZATION_RETRY_OBSERVER.try_with(Clone::clone).ok();
    // An installed task-local always decodes the session's decision: `Some`
    // is the configured policy, `None` means retries are disabled (one
    // attempt). A standalone caller (no task-local) keeps the upstream
    // default policy.
    let policy = match SUMMARIZATION_RETRY_POLICY.try_with(Clone::clone) {
        Ok(policy) => policy,
        Err(_) => Some(pir_ai_types::util::AgentRetryPolicy::default()),
    };
    let signal = SUMMARIZATION_RETRY_SIGNAL
        .try_with(Clone::clone)
        .ok()
        .flatten();
    let max_retries = policy
        .as_ref()
        .map_or(0, |policy: &pir_ai_types::util::AgentRetryPolicy| {
            policy.max_retries
        });
    let mut attempt: u32 = 0;
    let mut retried = false;
    loop {
        // A provider failure does NOT arrive as `Err`: the stream terminates
        // with `Ok(AssistantMessage)` whose `stop_reason` is `Error` and whose
        // `error_message` carries the provider text ("HTTP 429: ..."). The
        // retry classifier below must see that text, otherwise a retryable
        // 429/5xx ends the whole compaction on the FIRST attempt (ACC3-001).
        let outcome: Result<AssistantMessage, String> = match (complete)(context.clone()).await {
            Ok(response) => {
                // The provider bills every completed request, including the
                // ones that terminate with `stop_reason == Error` (HTTP 429,
                // 5xx) or `Length` (a truncated summary). Record the usage
                // BEFORE validation/retry can drop the message, so a failed
                // compaction attempt still reports what it consumed
                // (ACC3-002).
                report_summarization_usage(response.usage);
                if response.stop_reason == StopReason::Error {
                    // A provider failure does NOT arrive as `Err`: the stream
                    // terminates with `Ok(AssistantMessage)` whose
                    // `stop_reason` is `Error` and whose `error_message`
                    // carries the provider text ("HTTP 429: ..."). Turn it
                    // back into the bare error text so the retry classifier
                    // below sees it, otherwise a retryable 429/5xx ends the
                    // whole compaction on the FIRST attempt (ACC3-001). The
                    // caller adds the "{label} failed:" prefix exactly once.
                    Err(response
                        .error_message
                        .as_deref()
                        .map(str::to_owned)
                        .unwrap_or_else(|| "Unknown provider error".to_owned()))
                } else {
                    Ok(response)
                }
            }
            Err(error) => Err(error),
        };
        match outcome {
            Ok(response) => {
                if retried {
                    if let Some(observer) = observer.as_ref() {
                        observer(SummarizationRetryEvent::Finished);
                    }
                }
                return Ok(response);
            }
            Err(error) => {
                // Upstream `retryAssistantCall`: a non-retryable error
                // (quota/billing exhaustion, auth, a config problem) and an
                // exhausted budget both return immediately.
                if attempt >= max_retries
                    || !pir_ai_types::util::is_retryable_provider_error_text(&error)
                {
                    if retried {
                        if let Some(observer) = observer.as_ref() {
                            observer(SummarizationRetryEvent::Finished);
                        }
                    }
                    return Err(error);
                }
                attempt += 1;
                let (base_delay_ms, max_agent_delay_ms) = policy.as_ref().map_or(
                    (0, 0),
                    |policy: &pir_ai_types::util::AgentRetryPolicy| {
                        (policy.base_delay_ms, policy.max_agent_delay_ms)
                    },
                );
                let delay_ms = pir_ai_types::util::retry_delay_ms(
                    base_delay_ms,
                    u64::from(attempt),
                    Some(max_agent_delay_ms),
                );
                // The scheduled notification fires before the backoff and the
                // attempt-start after it (upstream `onRetryScheduled` /
                // `onRetryAttemptStart`).
                if let Some(observer) = observer.as_ref() {
                    observer(SummarizationRetryEvent::Scheduled {
                        attempt,
                        max_attempts: max_retries,
                        delay_ms,
                        error_message: error,
                    });
                }
                tracing::warn!(
                    "summarization stream dropped; retry {attempt}/{max_retries} in {delay_ms} ms (upstream retryAssistantCall)"
                );
                let delay = std::time::Duration::from_millis(delay_ms);
                match signal.as_ref() {
                    Some(signal) => {
                        if signal.is_aborted() {
                            if let Some(observer) = observer.as_ref() {
                                observer(SummarizationRetryEvent::Finished);
                            }
                            return Err("request aborted".to_owned());
                        }
                        // Race the backoff against the run's abort without a
                        // `select!` (this crate does not enable tokio's
                        // `macros`): `timeout` resolving Ok means the signal
                        // fired first.
                        if tokio::time::timeout(delay, signal.cancelled())
                            .await
                            .is_ok()
                        {
                            if let Some(observer) = observer.as_ref() {
                                observer(SummarizationRetryEvent::Finished);
                            }
                            return Err("request aborted".to_owned());
                        }
                    }
                    None => tokio::time::sleep(delay).await,
                }
                if let Some(observer) = observer.as_ref() {
                    observer(SummarizationRetryEvent::AttemptStart);
                }
                retried = true;
            }
        }
    }
}

pub fn combine_usage(a: Usage, b: Usage) -> Usage {
    // Optional splits (upstream `usage-totals.ts:31-47`): keep each split when
    // EITHER side reports it — a missing side contributes zero to the sum.
    let sum_opt =
        |a: Option<u64>, b: Option<u64>| a.map(|a| a.saturating_add(b.unwrap_or(0))).or(b);
    Usage {
        input: a.input.saturating_add(b.input),
        output: a.output.saturating_add(b.output),
        cache_read: a.cache_read.saturating_add(b.cache_read),
        cache_write: a.cache_write.saturating_add(b.cache_write),
        cache_write_1h: sum_opt(a.cache_write_1h, b.cache_write_1h),
        reasoning: sum_opt(a.reasoning, b.reasoning),
        total_tokens: a.total_tokens.saturating_add(b.total_tokens),
        cost: pir_ai_types::Cost {
            input: a.cost.input + b.cost.input,
            output: a.cost.output + b.cost.output,
            cache_read: a.cost.cache_read + b.cost.cache_read,
            cache_write: a.cost.cache_write + b.cost.cache_write,
            total: a.cost.total + b.cost.total,
            // A sum is provider-reported only when every part is (upstream
            // `combineUsage`).
            total_from_provider: Some(
                a.cost.total_from_provider == Some(true)
                    && b.cost.total_from_provider == Some(true),
            ),
        },
    }
}

/// [`extract_file_ops_from_messages`] over borrowed messages (the borrowed
/// preparation path clones nothing to scan tool calls).
pub fn extract_file_ops_from_message_refs(messages: &[&Message], ops: &mut FileOperations) {
    for message in messages {
        extract_file_ops_from_message(message, ops);
    }
}

/// The ONE per-message file-op rule shared by the owned list, the borrowed
/// list, and the projected-entry scan.
pub fn extract_file_ops_from_message(message: &Message, ops: &mut FileOperations) {
    match message {
        Message::ToolResult(result) => {
            if let Some(calls) = result
                .details
                .as_ref()
                .and_then(|details| details.get("nestedCalls"))
                .and_then(|nested| nested.get("calls"))
                .and_then(JsonValue::as_array)
            {
                for call in calls {
                    add_file_op(
                        call.get("name").and_then(JsonValue::as_str).unwrap_or(""),
                        call.get("arguments"),
                        ops,
                    );
                }
            }
        }
        Message::Assistant(assistant) => {
            for block in &assistant.content {
                let ContentBlock::ToolCall(call) = block else {
                    continue;
                };
                let arguments = serde_json::to_value(&call.arguments).unwrap_or_default();
                add_file_op(&call.name, Some(&arguments), ops);
            }
        }
        _ => {}
    }
}

/// Scan the messages of ONE projected entry in place: the old shape built a
/// `Vec<&Message>` per entry just to feed [`extract_file_ops_from_message_refs`].
pub fn extract_file_ops_from_entry<E: ProjectedEntry>(entry: &E, ops: &mut FileOperations) {
    for message in entry.messages() {
        extract_file_ops_from_message(message, ops);
    }
}

// ============================================================================
// Message framing (the local twin of `session_manager::projection::user_text_message_owned`)
// ============================================================================

/// [`Message::User`] with one text block, taking ownership of the text.
///
/// This is the only session-projection helper the moved engine needed:
/// `summarizer_context_owned` wraps the serialized chunk in a user message.
/// `pir-session::session_manager::projection::user_text_message_owned` builds
/// the identical message (same five `None` fields, same timestamp source) and
/// stays authoritative for the projection; the fields are pinned by
/// `pir-session`'s `compaction::tests::summarizer_prompt_message_matches_projection`.
fn user_text_message_owned(text: String, timestamp: u64) -> Message {
    Message::User(UserMessage {
        role: UserRole::User,
        content: vec![ContentBlock::Text(TextContent {
            text,
            text_signature: None,
        })],
        tools_added: None,
        tools_removed: None,
        sections: None,
        timestamp,
    })
}
