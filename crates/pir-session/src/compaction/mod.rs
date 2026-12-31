//! Context compaction for long sessions (upstream
//! `packages/coding-agent/src/core/compaction/compaction.ts` + `utils.ts`).
//!
//! The algorithmic pieces (estimation, trigger predicate, projected cut
//! point) live in [`algorithm`]; the prompts in [`prompts`]. This module
//! ports upstream's reworked algorithm:
//!
//! - [`prepare_compaction`] mirrors upstream `prepareCompaction`: it computes
//!   the cut point over PROJECTED entries, keeps only the newest compaction's
//!   summary for iterative update, and splits turns (cut at an assistant
//!   message) into a history span plus a turn prefix.
//! - [`compact_with_preparation`] mirrors upstream `compact`: ONE history
//!   summarizer call, plus — for split turns — a second, smaller turn-prefix
//!   summarizer call using the "checkpoint" framing prompt, merged with the
//!   `**Turn Context (split turn):**` separator.
//! - [`recover_from_overflow`] keeps pir's context-overflow recovery (drop
//!   the failed trailing assistant message and compact once).
//!
//! Deviations from upstream, by design:
//!
//! - `cacheRetention: "none"` and fresh routing session ids are provider
//!   options owned by the caller's [`CompleteFn`] implementation.
//! - Upstream `custom_message`/`bashExecution`/`branchSummary`/
//!   `compactionSummary` agent-message roles are rendered as their framed
//!   user-text equivalents before summarization (pir's `Message` union has no
//!   such roles).
//! - The file-op extraction reads codemode `nestedCalls` defensively from the
//!   tool result's `details` object (upstream reads a typed `nestedCalls`
//!   field on the message).
//! - **Bounded (chunked) summarization** ([`chunking`]): upstream always
//!   sends ONE summarizer request over the whole span. A span that does not
//!   fit the model window is split into turn-aligned chunks and summarized
//!   sequentially, each chunk folding into the running summary through the
//!   existing "update" prompt. A span that fits keeps the single upstream
//!   call byte for byte; the chunked shape is a pir extension (the session
//!   format and the persisted summary shape are unchanged).
//!
//! Token estimation: the upstream `chars / 4` heuristic underestimates CJK
//! transcripts by up to 4x. All production estimators now share the
//! Unicode-aware unit counter in [`algorithm`] (CJK ≈1 token/char, ASCII
//! ≈4 chars/token, emoji weighted separately); `CHARS_PER_TOKEN` remains only
//! as a legacy compatibility constant.

// ---------------------------------------------------------------------------
// The engine-free half lives in `pir-compaction` (architecture candidate C2)
// ---------------------------------------------------------------------------
//
// `algorithm`, `chunking`, `evidence` and `prompts` moved verbatim, together
// with the summarization engine that used to sit at this module's root
// (serialization, the chunk writer, span framing, the retry/usage plumbing and
// the file-operation ledger). They depend only on `pir-ai-types`, so the
// policy can be reused without the session store. The glob re-export below
// keeps every historical `pir_session::compaction::…` (and therefore
// `pir::compaction::…`) path resolving unchanged.
//
// What stays HERE is what needs the session data plane:
// - projection-backed preparation (`prepare_compaction*`,
//   `compact_with_preparation*`, `compaction_fn`, `compact_context`,
//   `recover_from_overflow`) over `ProjectedEntry`;
// - [`branch_summarization`], which walks `SessionManager` and renders entries
//   through `session_manager::projection`;
// - [`paged`], which reads the session's tail page.
pub mod branch_summarization;
pub mod paged;

pub use pir_compaction::*;

use std::sync::Arc;

use serde_json::Value as JsonValue;
use tracing::Instrument;

use crate::session_manager::projection::user_text_message;
pub use algorithm::{
    estimate_projected_context_tokens, estimate_projected_context_tokens_with_tail,
    estimate_request_projected_context_tokens, estimate_request_projected_context_tokens_floor,
    estimate_request_projected_context_tokens_pair,
    estimate_request_projected_context_tokens_pair_pi, find_projected_cut_point,
    is_cut_point_message, is_turn_start_message, materialize_projected_tail, projection_cut_refs,
    projection_materializations, reset_projection_materializations, should_compact,
    should_compact_tokens, CompactionConfig, CutEntry, CutEntryRef, CutPointResult, PathEntry,
    PathEntryMeta, PathEntryShared, ProjectedEntry,
};
use pir_ai_types::util::now_ms;
use pir_ai_types::{seam::CompactionFn, BoxFuture};
use pir_ai_types::{ContentBlock, Context, Message, Model};

/// The projection metadata type, re-exported at its historical
/// `compaction::ProjectionEntryMeta` path.
///
/// It stays in this crate (`crate::projection_types`) because `SessionManager`
/// builds it; the algorithms take it through
/// [`pir_compaction::algorithm::CutEntryMeta`], implemented below.
pub use crate::projection_types::ProjectionEntryMeta;

// ---------------------------------------------------------------------------
// The projection seam of the extracted algorithms
// ---------------------------------------------------------------------------

/// `ProjectionEntryMeta` is the metadata half of a projection: the raw entry
/// plus the number of model-visible messages it contributes. The extracted
/// algorithms take that behaviour (not the type) so they can run without the
/// session store.
impl pir_compaction::algorithm::CutEntryMeta for ProjectionEntryMeta {
    fn source_entry(&self) -> &Arc<crate::session_manager::FileEntry> {
        &self.source_entry
    }
    fn message_count(&self) -> usize {
        self.message_count
    }
}

/// `ProjectedSessionEntry` is a MATERIALIZED projection entry: the raw entry
/// plus its range in the projection's aggregate message list.
impl pir_compaction::algorithm::ProjectionEntrySource
    for crate::projection_types::ProjectedSessionEntry
{
    fn source_entry(&self) -> &Arc<crate::session_manager::FileEntry> {
        &self.source_entry
    }
    fn messages_in<'a>(&self, projection_messages: &'a [Message]) -> &'a [Message] {
        crate::projection_types::ProjectedSessionEntry::messages_in(self, projection_messages)
    }
}

/// Injectable non-streaming completion callback.  The caller supplies the
/// mechanism (in the engine, draining a `ProviderRegistry` stream; tests inject
/// fakes).  Returning `Err` fails the compaction.
///
/// The implementation owns the provider call options that pir's [`Context`]
/// cannot carry (`cacheRetention: "none"`, upstream `completeSummarization`).
/// Summarization requests deliberately set NO `maxTokens`: the provider sizes
/// output from the actual request using the model's own output limit reduced to
/// fit the remaining context, exactly as for normal turns (upstream #11036).
/// `reserveTokens` only controls when compaction starts.
pub use pir_ai_types::CompleteFn;

pub use branch_summarization::{
    branch_summary_max_tokens, collect_entries_for_branch_summary, collect_entries_for_new_leaf,
    generate_branch_summary, generate_branch_summary_with_observer, prepare_branch_entries,
    BranchPreparation, BranchSummaryResult, CollectEntriesResult,
    DEFAULT_BRANCH_SUMMARY_RESERVE_TOKENS,
};
pub use chunking::{
    chunk_estimated_tokens, span_estimated_tokens, split_summarization_chunks,
    summarization_chunk_budget, summarizer_window_error, StreamingChunker, SummarizationChunk,
    SummarizationChunkBudget, FALLBACK_CONTEXT_WINDOW, MIN_CHUNK_BUDGET_TOKENS,
    MIN_SUMMARIZER_CHUNK_TOKENS, MIN_SUMMARY_OUTPUT_TOKENS, SUMMARIZER_CONTEXT_SAFETY_TOKENS,
    SUMMARIZER_FRAMING_ALLOWANCE_TOKENS,
};
pub use paged::{
    compact_paged, paged_chunk_budget, paged_requires_widening, resident_kept_messages,
    PagedCompaction, PagedCompactionError, PagedCompactionStats,
};
pub use pir_ai_types::{
    calculate_context_tokens, char_token_units, estimate_context_tokens,
    estimate_context_tokens_conservative, estimate_message_tokens,
    estimate_message_tokens_conservative, estimate_prompt_tokens,
    estimate_prompt_tokens_conservative, estimate_request_context_tokens,
    estimate_request_context_tokens_conservative, estimate_request_messages_tokens,
    estimate_request_messages_tokens_floor, estimate_text_tokens,
    estimate_text_tokens_conservative, text_token_units, ContextUsageEstimate, MessageSequence,
    CHARS_PER_TOKEN, CONSERVATIVE_CHARS_PER_TOKEN, ESTIMATED_IMAGE_CHARS,
};

/// Pre-calculated compaction plan (upstream `CompactionPreparation`).
#[derive(Debug, Clone)]
pub struct CompactionPreparation {
    /// Session entry id of the first kept entry; `None` when the cut lands on
    /// a not-yet-persisted message (the compaction entry self-retains).
    pub first_kept_entry_id: Option<String>,
    /// Messages that will be summarized and discarded.
    pub messages_to_summarize: Vec<Message>,
    /// Messages that will be turned into a turn-prefix summary (split turns).
    pub turn_prefix_messages: Vec<Message>,
    /// Whether this is a split turn (cut point in the middle of a turn).
    pub is_split_turn: bool,
    /// Estimated context tokens before compaction.
    pub tokens_before: u64,
    /// Summary from the previous compaction, for iterative update.
    pub previous_summary: Option<String>,
    /// File operations extracted from the summarized span.
    pub file_ops: FileOperations,
    /// Index into the flat projected message list where the kept messages
    /// start (surfaces as `firstKeptIndex`).
    pub first_kept_message_index: usize,
    /// Kept messages (everything from the cut point onward).
    pub kept_messages: Vec<Message>,
    /// Compaction settings in effect.
    pub settings: CompactionConfig,
}

/// The BORROWED twin of the upstream `getMessagesFromProjectedEntryForCompaction`
/// filter: compaction entries contribute nothing (they are represented by the
/// previous summary) and system messages are prompt state, replayed by the
/// compaction entry.
fn span_messages<'a, E: ProjectedEntry>(entry: &'a E) -> impl Iterator<Item = &'a Message> + 'a {
    entry
        .messages()
        .iter()
        .filter(|message| !matches!(message, Message::System(_)))
        .filter(move |_| !entry.is_compaction())
}

/// Whether the entry contributes at least one message to a summarized span.
fn span_has_messages<E: ProjectedEntry>(entry: &E) -> bool {
    span_messages(entry).next().is_some()
}

/// Entry-level index arithmetic of a compaction preparation, shared by the
/// owned and the borrowed materializers so the two can never drift.
struct PreparationPlan {
    first_kept_entry_id: Option<String>,
    tokens_before: u64,
    previous_summary: Option<String>,
    file_ops: FileOperations,
    first_kept_message_index: usize,
    /// Entry range of the history span (summarized and discarded).
    history_span: std::ops::Range<usize>,
    /// Entry range of the split-turn prefix span (empty unless split).
    turn_prefix_span: std::ops::Range<usize>,
    /// Entry range of the kept tail.
    kept_span: std::ops::Range<usize>,
    is_split_turn: bool,
}

/// Compute the compaction plan over PROJECTED entries (upstream
/// `prepareCompaction`): the cut point, the summarized spans, the kept tail,
/// the previous summary, and the file-operation tracking.
fn plan_compaction<E: ProjectedEntry, P: PathEntry>(
    projected: &[E],
    path_entries: &[P],
    settings: &CompactionConfig,
) -> Option<PreparationPlan> {
    plan_compaction_with_budget(projected, path_entries, settings.keep_recent_tokens, false)
}

/// `plan_compaction` with an explicit keep budget, and an optional
/// compact-everything plan.
///
/// `compact_all` is the manual-`/compact` fallback when the request is already
/// over the context threshold but the conversation itself is smaller than the
/// keep-recent budget (a tiny transcript behind a huge system prompt/tool
/// loadout, or a provider usage record that puts the request near the window).
/// The normal cut would keep the whole conversation, report "nothing to
/// compact", and leave the user with no way to checkpoint the session; this
/// plan summarizes every projected message and keeps no tail.
fn plan_compaction_with_budget<E: ProjectedEntry, P: PathEntry>(
    projected: &[E],
    path_entries: &[P],
    keep_recent_tokens: u64,
    compact_all: bool,
) -> Option<PreparationPlan> {
    if let Some(last) = path_entries.last() {
        if last.is_compaction() {
            return None;
        }
    }

    // The newest compaction is projected first. Older compaction entries can
    // still occur in its retained raw range, but their projected contribution
    // is empty.
    let prev_compaction_index = projected
        .iter()
        .position(|entry| entry.is_compaction() && !entry.messages().is_empty());

    let mut previous_summary: Option<String> = None;
    let mut previous_details: Option<JsonValue> = None;
    let mut boundary_start = 0usize;
    if let Some(index) = prev_compaction_index {
        let entry = &projected[index];
        previous_summary = entry.compaction_summary().map(str::to_owned);
        if !entry.compaction_from_hook() {
            previous_details = entry.compaction_details().cloned();
        }
        boundary_start = index + 1;
    }

    let tokens_before = estimate_projected_context_tokens(projected, path_entries).tokens;
    let cut_point = if compact_all {
        CutPointResult {
            first_kept_entry_index: projected.len(),
            turn_start_index: -1,
            is_split_turn: false,
        }
    } else {
        find_projected_cut_point(
            projected,
            boundary_start,
            projected.len(),
            keep_recent_tokens,
        )
    };

    let first_kept_entry_id = projected
        .get(cut_point.first_kept_entry_index)
        .and_then(|entry| entry.id().map(str::to_owned));
    let history_end = if cut_point.is_split_turn {
        cut_point.turn_start_index.max(0) as usize
    } else {
        cut_point.first_kept_entry_index
    };

    // Flat message index where the kept range starts (for firstKeptIndex).
    let first_kept_message_index: usize = projected[..cut_point.first_kept_entry_index]
        .iter()
        .map(|entry| entry.messages().len())
        .sum();

    let history_span = boundary_start..history_end;
    let turn_prefix_span = if cut_point.is_split_turn {
        cut_point.turn_start_index.max(0) as usize..cut_point.first_kept_entry_index
    } else {
        0..0
    };
    let kept_span = cut_point.first_kept_entry_index.min(projected.len())..projected.len();

    // No `Vec<&Message>` per entry: the old shape allocated one just to test
    // emptiness and another for the file-op scan of every entry.
    let history_empty = projected[history_span.clone()]
        .iter()
        .all(|entry| !span_has_messages(entry));
    let turn_prefix_empty = projected[turn_prefix_span.clone()]
        .iter()
        .all(|entry| !span_has_messages(entry));
    if history_empty && turn_prefix_empty {
        return None;
    }

    // Extract file operations from the summarized span and the previous
    // compaction's details (plus the turn prefix when splitting).
    let mut file_ops = FileOperations::default();
    carry_previous_file_ops(previous_details.as_ref(), &mut file_ops);
    for entry in &projected[history_span.clone()] {
        extract_file_ops_from_entry(entry, &mut file_ops);
    }
    if cut_point.is_split_turn {
        for entry in &projected[turn_prefix_span.clone()] {
            extract_file_ops_from_entry(entry, &mut file_ops);
        }
    }

    Some(PreparationPlan {
        first_kept_entry_id,
        tokens_before,
        previous_summary,
        file_ops,
        first_kept_message_index,
        history_span,
        turn_prefix_span,
        kept_span,
        is_split_turn: cut_point.is_split_turn,
    })
}

/// Compute the compaction plan over PROJECTED entries (upstream
/// `prepareCompaction`).
///
/// `path_entries` is the raw leaf path the projection was built from (used
/// for the "newest entry is a compaction" short-circuit and the stale-usage
/// check); `projected` holds the light projected entries.
///
/// The OWNED shape (public API, tests, the ephemeral path): the spans are
/// materialized. The session paths use [`prepare_compaction_refs`], which runs
/// the identical plan without cloning the conversation.
pub fn prepare_compaction<E: ProjectedEntry, P: PathEntry>(
    projected: &[E],
    path_entries: &[P],
    settings: &CompactionConfig,
) -> Option<CompactionPreparation> {
    let plan = plan_compaction(projected, path_entries, settings)?;
    let messages_to_summarize: Vec<Message> = projected[plan.history_span.clone()]
        .iter()
        .flat_map(|entry| span_messages(entry).cloned())
        .collect();
    let turn_prefix_messages: Vec<Message> = projected[plan.turn_prefix_span.clone()]
        .iter()
        .flat_map(|entry| span_messages(entry).cloned())
        .collect();
    let kept_messages: Vec<Message> = projected[plan.kept_span.clone()]
        .iter()
        .flat_map(|entry| entry.messages().iter().cloned())
        .collect();
    Some(CompactionPreparation {
        first_kept_entry_id: plan.first_kept_entry_id,
        messages_to_summarize,
        turn_prefix_messages,
        is_split_turn: plan.is_split_turn,
        tokens_before: plan.tokens_before,
        previous_summary: plan.previous_summary,
        file_ops: plan.file_ops,
        first_kept_message_index: plan.first_kept_message_index,
        kept_messages,
        settings: settings.clone(),
    })
}

/// The BORROWED compaction preparation: same plan, but every span is a list of
/// references into the caller's projected messages and tail — the shape the
/// session paths (auto/manual/navigate-tree compaction) consume, so a
/// transcript-sized span is never cloned just to be summarized.
#[derive(Debug, Clone)]
pub struct BorrowedCompactionPreparation<'a> {
    /// Session entry id of the first kept entry (`None` on a not-yet-persisted
    /// cut point; the compaction entry then self-retains).
    pub first_kept_entry_id: Option<String>,
    /// Messages that will be summarized and discarded (borrowed).
    pub messages_to_summarize: Vec<&'a Message>,
    /// Split-turn prefix messages (borrowed).
    pub turn_prefix_messages: Vec<&'a Message>,
    pub is_split_turn: bool,
    pub tokens_before: u64,
    /// Summary from the previous compaction, for iterative update.
    pub previous_summary: Option<String>,
    /// File operations extracted from the summarized span.
    pub file_ops: FileOperations,
    /// Index into the flat projected message list where the kept messages
    /// start (surfaces as `firstKeptIndex`).
    pub first_kept_message_index: usize,
    /// Kept messages, borrowed (the caller materializes the tail it needs).
    pub kept_messages: Vec<&'a Message>,
    /// Compaction settings in effect.
    pub settings: CompactionConfig,
}

/// [`prepare_compaction`] without materializing any span.
pub fn prepare_compaction_refs<'a, E: ProjectedEntry, P: PathEntry>(
    projected: &'a [E],
    path_entries: &[P],
    settings: &CompactionConfig,
) -> Option<BorrowedCompactionPreparation<'a>> {
    let plan = plan_compaction(projected, path_entries, settings)?;
    Some(borrowed_preparation(projected, plan, settings))
}

/// [`prepare_compaction_refs`] with an explicit keep-recent budget.
///
/// Callers that know the routed model's context window pass
/// [`CompactionConfig::effective_keep_recent_tokens`] here so a default keep
/// window larger than the model's window cannot suppress every cut.
pub fn prepare_compaction_refs_with_keep<'a, E: ProjectedEntry, P: PathEntry>(
    projected: &'a [E],
    path_entries: &[P],
    settings: &CompactionConfig,
    keep_recent_tokens: u64,
) -> Option<BorrowedCompactionPreparation<'a>> {
    let plan = plan_compaction_with_budget(projected, path_entries, keep_recent_tokens, false)?;
    Some(borrowed_preparation(projected, plan, settings))
}

/// Summarize EVERY projected message (no kept tail).
///
/// The manual-`/compact` fallback for a request that is already over the
/// context threshold while the transcript itself fits inside the keep-recent
/// window. Returns `None` when there is no conversation content to summarize
/// (or the newest leaf entry is already a compaction).
pub fn prepare_compaction_refs_forced<'a, E: ProjectedEntry, P: PathEntry>(
    projected: &'a [E],
    path_entries: &[P],
    settings: &CompactionConfig,
) -> Option<BorrowedCompactionPreparation<'a>> {
    let plan =
        plan_compaction_with_budget(projected, path_entries, settings.keep_recent_tokens, true)?;
    Some(borrowed_preparation(projected, plan, settings))
}

fn borrowed_preparation<'a, E: ProjectedEntry>(
    projected: &'a [E],
    plan: PreparationPlan,
    settings: &CompactionConfig,
) -> BorrowedCompactionPreparation<'a> {
    let messages_to_summarize: Vec<&Message> = projected[plan.history_span.clone()]
        .iter()
        .flat_map(|entry| span_messages(entry))
        .collect();
    let turn_prefix_messages: Vec<&Message> = projected[plan.turn_prefix_span.clone()]
        .iter()
        .flat_map(|entry| span_messages(entry))
        .collect();
    let kept_messages: Vec<&Message> = projected[plan.kept_span.clone()]
        .iter()
        .flat_map(|entry| entry.messages().iter())
        .collect();
    BorrowedCompactionPreparation {
        first_kept_entry_id: plan.first_kept_entry_id,
        messages_to_summarize,
        turn_prefix_messages,
        is_split_turn: plan.is_split_turn,
        tokens_before: plan.tokens_before,
        previous_summary: plan.previous_summary,
        file_ops: plan.file_ops,
        first_kept_message_index: plan.first_kept_message_index,
        kept_messages,
        settings: settings.clone(),
    }
}

/// [`should_compact`] over a projected/borrowed basis, taking the maximum of
/// the usage-grounded estimate and a content-only floor.
///
/// The usage record normally describes the exact request, but a stale or
/// understated record (common with relays and mocked providers) must not hide
/// a transcript that alone exceeds the window. The floor only counts content
/// actually sent, so the maximum is never below the real request size.
///
/// Both numbers come from ONE traversal of the basis under upstream pi's
/// COMPACTION weight ([`estimate_request_projected_context_tokens_pair_pi`],
/// PIR-BIN-095): `chars / 4` per message with CJK counted like ASCII, so a
/// Chinese transcript compacts when pi would rather than four times earlier.
/// The transcript's per-message weight, the leading prompt's text and its JSON
/// tool declarations are each computed once per request, and no
/// `Vec<&Message>` view is materialized.
pub fn should_compact_request_refs<E: ProjectedEntry, P: PathEntry>(
    projected: &[E],
    path_entries: &[P],
    system_prompt: Option<&str>,
    tools: Option<&[pir_ai_types::Tool]>,
    model: &Model,
    config: &CompactionConfig,
) -> bool {
    let (estimate, floor) = estimate_request_projected_context_tokens_pair_pi(
        projected,
        &[],
        path_entries,
        system_prompt,
        tools,
    );
    should_compact_tokens(estimate.max(floor), model.context_window, config)
}

// ============================================================================
// Compaction execution (upstream `compact`)
// ============================================================================

/// Run the prepared compaction: generate summaries (history +, for split
/// turns, the turn prefix) and merge them into one summary with the file
/// operation sections appended.
pub async fn compact_with_preparation(
    preparation: CompactionPreparation,
    model: &Model,
    complete: Arc<CompleteFn>,
    custom_instructions: Option<&str>,
) -> Result<CompactionResult, String> {
    // Compaction span (upstream `TelemetryContext.startSpan("compaction")`):
    // carries the estimated context token count before the cut. Async-correct:
    // the span wraps the summarization body via `Instrument`.
    let span = tracing::info_span!("compaction.run", tokens_before = preparation.tokens_before);
    compact_with_preparation_in_span(preparation, model, complete, custom_instructions)
        .instrument(span)
        .await
}

/// The BORROWED twin of [`compact_with_preparation`]: identical summarization
/// and merge semantics over a preparation whose spans are references — the
/// session compaction paths use it so the summarized span is never cloned.
pub async fn compact_with_preparation_refs(
    preparation: BorrowedCompactionPreparation<'_>,
    model: &Model,
    complete: Arc<CompleteFn>,
    custom_instructions: Option<&str>,
) -> Result<CompactionResult, String> {
    let span = tracing::info_span!("compaction.run", tokens_before = preparation.tokens_before);
    compact_with_preparation_refs_in_span(preparation, model, complete, custom_instructions)
        .instrument(span)
        .await
}

/// Body of [`compact_with_preparation_refs`], executed inside the
/// `compaction.run` span. The retained tail is materialized here (it is the
/// bounded keep-recent window the rebuilt context owns).
async fn compact_with_preparation_refs_in_span(
    preparation: BorrowedCompactionPreparation<'_>,
    model: &Model,
    complete: Arc<CompleteFn>,
    custom_instructions: Option<&str>,
) -> Result<CompactionResult, String> {
    let BorrowedCompactionPreparation {
        first_kept_entry_id,
        messages_to_summarize,
        turn_prefix_messages,
        is_split_turn,
        tokens_before,
        previous_summary,
        file_ops,
        first_kept_message_index,
        kept_messages,
        settings,
    } = preparation;

    let (summary, summary_usage) = summarize_and_merge(SummaryRequest {
        messages_to_summarize: messages_to_summarize.as_slice(),
        turn_prefix_messages: turn_prefix_messages.as_slice(),
        is_split_turn,
        previous_summary: previous_summary.as_deref(),
        custom_instructions,
        model,
        settings: &settings,
        complete,
    })
    .await?;
    let mut summary = summary;
    let (read_files, modified_files) = compute_file_lists(&file_ops);
    // Deterministic evidence: carried from the previous summary (the earlier
    // span is no longer in the messages) plus everything visible in this
    // span. Appended before the file lists so the upstream-compatible
    // `<read-files>`/`<modified-files>` tags stay at the end of the summary.
    let evidence_block = build_evidence_block(
        previous_summary.as_deref(),
        messages_to_summarize.as_slice(),
        turn_prefix_messages.as_slice(),
    );
    summary.push_str(&evidence::format_evidence_block(&evidence_block));
    summary.push_str(&format_file_operations(&read_files, &modified_files));
    tracing::info!(
        summary_tokens = summary_usage.total_tokens,
        first_kept_index = first_kept_message_index,
        "compaction finished"
    );
    Ok(CompactionResult {
        summary,
        tokens_before,
        usage: summary_usage,
        first_kept_index: first_kept_message_index,
        first_kept_entry_id,
        retained_tail: kept_messages.into_iter().cloned().collect(),
        read_files,
        modified_files,
    })
}

/// Build the deterministic evidence block of one compaction: records carried
/// forward from the previous summary (parsed from its evidence section) plus
/// the history span and the split-turn prefix. Deduplication keeps the carry
/// chain from repeating facts across compactions.
fn build_evidence_block(
    previous_summary: Option<&str>,
    history: &[&Message],
    turn_prefix: &[&Message],
) -> evidence::EvidenceBlock {
    let mut block = previous_summary
        .and_then(evidence::parse_evidence_block)
        .unwrap_or_default();
    block.merge(evidence::collect_evidence_refs(history));
    block.merge(evidence::collect_evidence_refs(turn_prefix));
    block
}

/// One summarize-and-merge request: the spans to summarize and the settings
/// the summary runs with.
struct SummaryRequest<'a> {
    /// Messages that become the history checkpoint.
    messages_to_summarize: &'a [&'a Message],
    /// The new-turn prefix when the cut splits a turn.
    turn_prefix_messages: &'a [&'a Message],
    /// Whether the cut splits a turn.
    is_split_turn: bool,
    /// Summary of the history before this compaction, if any.
    previous_summary: Option<&'a str>,
    /// User-supplied summary instructions.
    custom_instructions: Option<&'a str>,
    /// The model that writes the summary.
    model: &'a Model,
    /// Compaction settings (prompt template, token budgets).
    settings: &'a CompactionConfig,
    /// The completion function the summary runs through.
    complete: Arc<CompleteFn>,
}

/// The shared summarize-and-merge body of both compaction entry points
/// (upstream `compact`): the history checkpoint, the split-turn checkpoint,
/// and the `**Turn Context (split turn):**` merge.
async fn summarize_and_merge(request: SummaryRequest<'_>) -> Result<(String, Usage), String> {
    let SummaryRequest {
        messages_to_summarize,
        turn_prefix_messages,
        is_split_turn,
        previous_summary,
        custom_instructions,
        model,
        settings,
        complete,
    } = request;
    // The model must never see (and therefore never paraphrase or duplicate)
    // the deterministic evidence block; it is rebuilt from the messages.
    let previous_summary_clean = previous_summary.map(evidence::strip_evidence_block);
    let previous_summary = previous_summary_clean.as_deref();
    if is_split_turn && !turn_prefix_messages.is_empty() {
        let mut history_text = previous_summary.unwrap_or("No prior history.").to_owned();
        let mut history_usage: Option<Usage> = None;
        if !messages_to_summarize.is_empty() {
            let (text, usage) = run_history_summary(
                messages_to_summarize,
                previous_summary,
                custom_instructions,
                model,
                settings,
                Arc::clone(&complete),
            )
            .await?;
            history_text = text;
            history_usage = Some(usage);
        }
        let (turn_prefix_text, turn_prefix_usage) = run_turn_prefix_summary(
            turn_prefix_messages,
            custom_instructions,
            model,
            settings,
            complete,
        )
        .await?;
        let summary = format!(
            "{history_text}\n\n---\n\n**Turn Context (split turn):**\n\n{turn_prefix_text}"
        );
        let summary_usage = history_usage
            .map(|history| combine_usage(history, turn_prefix_usage))
            .unwrap_or(turn_prefix_usage);
        Ok((summary, summary_usage))
    } else {
        run_history_summary(
            messages_to_summarize,
            previous_summary,
            custom_instructions,
            model,
            settings,
            complete,
        )
        .await
    }
}

/// Body of [`compact_with_preparation`], executed inside the `compaction.run`
/// span.
async fn compact_with_preparation_in_span(
    preparation: CompactionPreparation,
    model: &Model,
    complete: Arc<CompleteFn>,
    custom_instructions: Option<&str>,
) -> Result<CompactionResult, String> {
    let CompactionPreparation {
        first_kept_entry_id,
        messages_to_summarize,
        turn_prefix_messages,
        is_split_turn,
        tokens_before,
        previous_summary,
        file_ops,
        first_kept_message_index,
        kept_messages,
        settings,
    } = preparation;

    // The shared body runs over borrowed spans; the owned lists stay alive
    // for it (no copy is made to call it).
    let history_refs: Vec<&Message> = messages_to_summarize.iter().collect();
    let turn_prefix_refs: Vec<&Message> = turn_prefix_messages.iter().collect();
    let (summary_text, summary_usage) = summarize_and_merge(SummaryRequest {
        messages_to_summarize: history_refs.as_slice(),
        turn_prefix_messages: turn_prefix_refs.as_slice(),
        is_split_turn,
        previous_summary: previous_summary.as_deref(),
        custom_instructions,
        model,
        settings: &settings,
        complete,
    })
    .await?;
    let mut summary = summary_text;

    // Compute file lists and append to the summary.
    let (read_files, modified_files) = compute_file_lists(&file_ops);
    let evidence_block = build_evidence_block(
        previous_summary.as_deref(),
        history_refs.as_slice(),
        turn_prefix_refs.as_slice(),
    );
    summary.push_str(&evidence::format_evidence_block(&evidence_block));
    summary.push_str(&format_file_operations(&read_files, &modified_files));

    // Compaction summary (upstream `addEvent`/`setStatus` on the compaction
    // span): one line per successful compaction with the summary token usage
    // and the cut point.
    tracing::info!(
        summary_tokens = summary_usage.total_tokens,
        first_kept_index = first_kept_message_index,
        "compaction finished"
    );
    Ok(CompactionResult {
        summary,
        tokens_before,
        usage: summary_usage,
        first_kept_index: first_kept_message_index,
        first_kept_entry_id,
        retained_tail: kept_messages,
        read_files,
        modified_files,
    })
}

/// The framed summary user message replayed after a compaction (upstream
/// `createCompactionSummaryMessage` + `convertToLlm` framing).
fn compaction_summary_message(summary: &str) -> Message {
    user_text_message(
        &format!(
            "{}{}{}",
            prompts::COMPACTION_SUMMARY_PREFIX,
            summary,
            prompts::COMPACTION_SUMMARY_SUFFIX
        ),
        now_ms(),
    )
}

/// [`rebuilt_context`]'s token estimate WITHOUT materializing the rebuilt
/// message list (PROTOCOL v5 memory-copy rule).
///
/// A session-backed compaction only needs `estimatedTokensAfter`: the rebuilt
/// context is not installed anywhere (the session re-reads its projection from
/// the persisted compaction entry). Building it just to estimate cloned the
/// whole retained tail (once more on top of the `CompactionResult`'s own copy)
/// plus the system prompt. This walks the same summary + retained messages by
/// reference, with exactly the estimate `estimate_context_tokens` produces.
pub fn estimate_compacted_context_tokens(summary: &str, retained_tail: &[Message]) -> u64 {
    let summary_message = compaction_summary_message(summary);
    let mut messages: Vec<&Message> = Vec::with_capacity(1 + retained_tail.len());
    messages.push(&summary_message);
    messages.extend(retained_tail.iter());
    algorithm::estimate_context_tokens_over(messages.as_slice(), false).tokens
}

/// Rebuild a context after a successful compaction: the framed summary user
/// message followed by the kept messages.
pub fn rebuilt_context(original: &Context, result: &CompactionResult) -> Context {
    let mut messages = Vec::with_capacity(1 + result.retained_tail.len());
    messages.push(compaction_summary_message(&result.summary));
    messages.extend(result.retained_tail.iter().cloned());
    Context {
        system_prompt: original.system_prompt.clone(),
        messages,
        tools: original.tools.clone(),
    }
}

// ============================================================================
// Agent-loop hook (message-level fallback for session-less contexts)
// ============================================================================

/// Build the agent-loop compaction hook from a Context alone (session-less
/// callers): each message is treated as its own projected entry, so the cut
/// point can never carry a session entry id.
///
/// When the trigger fires, the hook cuts and makes the summarizer call(s);
/// on failure it returns the original context unchanged (upstream aborts
/// persistence on failure).
pub fn compaction_fn(model: Model, complete: CompleteFn, config: CompactionConfig) -> CompactionFn {
    let complete = Arc::new(complete);
    Box::new(move |context: Arc<Context>| {
        let model = model.clone();
        let complete = Arc::clone(&complete);
        let config = config.clone();
        Box::pin(async move {
            if !should_compact(&context, &model, &config) {
                // Identity preserved: the loop's "did it compact?" check is a
                // pointer comparison, not a structural one.
                return context;
            }
            // Borrowed basis: one synthetic entry per message, no clones.
            let refs: Vec<CutEntryRef<'_>> = context
                .messages
                .iter()
                .map(CutEntryRef::from_message)
                .collect();
            let result = match prepare_compaction_refs(&refs, &[] as &[PathEntryMeta], &config) {
                Some(preparation) => {
                    compact_with_preparation_refs(preparation, &model, complete, None).await
                }
                None => Err("compaction found no messages to summarize".to_string()),
            };
            match result {
                Ok(result) => Arc::new(rebuilt_context(&context, &result)),
                Err(_) => context,
            }
        })
    })
}

/// Run one message-level compaction directly (upstream `compact` on a
/// session-less message list): cut, summarize, and return the result.
pub fn compact_context(
    context: Context,
    model: &Model,
    complete: Arc<CompleteFn>,
    config: &CompactionConfig,
    previous_summary: Option<&str>,
    custom_instructions: Option<&str>,
) -> BoxFuture<'static, Result<CompactionResult, String>> {
    // Borrowed basis: one synthetic entry per message (no clone of the
    // conversation); the future owns only the small plan metadata, so the
    // context is moved in rather than cloned.
    let model = model.clone();
    let config = config.clone();
    let previous_summary = previous_summary.map(str::to_owned);
    let custom_instructions = custom_instructions.map(str::to_owned);
    Box::pin(async move {
        let refs: Vec<CutEntryRef<'_>> = context
            .messages
            .iter()
            .map(CutEntryRef::from_message)
            .collect();
        let keep_recent_tokens = config.effective_keep_recent_tokens(model.context_window);
        let mut preparation = prepare_compaction_refs_with_keep(
            &refs,
            &[] as &[PathEntryMeta],
            &config,
            keep_recent_tokens,
        )
        .ok_or_else(|| "compaction found no messages to summarize".to_string())?;
        if previous_summary.is_some() {
            preparation.previous_summary = previous_summary;
        }
        compact_with_preparation_refs(
            preparation,
            &model,
            complete,
            custom_instructions.as_deref(),
        )
        .await
    })
}

// ============================================================================
// Overflow recovery
// ============================================================================

/// Recover from a context-overflow error (upstream trigger point 1 in
/// `agent-session.ts`): drop the failed trailing assistant message, compact
/// once, and hand the compacted context back for a single retry.
///
/// Returns `None` when there is no trailing assistant message to drop or the
/// compaction fails; the caller then keeps the original context.
///
/// M42: a context that ALREADY carries a compaction summary re-summarizes with
/// that summary as the previous one (upstream's `previousSummary` chain), so
/// the recovery EXTENDS what the earlier compaction established instead of
/// replacing it — a second overflow used to drop the first summary's
/// goal/decisions (and the deterministic evidence block inside it).
pub fn recover_from_overflow(
    context: Context,
    error_message: &str,
    model: &Model,
    complete: Arc<CompleteFn>,
    config: &CompactionConfig,
) -> BoxFuture<'static, Option<Context>> {
    let mut context = context;
    if !matches!(context.messages.last(), Some(Message::Assistant(_))) {
        return Box::pin(async { None });
    }
    context.messages.pop();
    // Read the head summary BEFORE the compaction moves the context in.
    let previous_summary = previous_compaction_summary(&context);

    let model = model.clone();
    let config = config.clone();
    let focus = format!("Recover from a context-overflow error: {error_message}");
    Box::pin(async move {
        match compact_context(
            context.clone(),
            &model,
            complete,
            &config,
            previous_summary.as_deref(),
            Some(&focus),
        )
        .await
        {
            Ok(result) => Some(rebuilt_context(&context, &result)),
            Err(_) => None,
        }
    })
}

/// The summary text of the compaction message heading `context`, when there is
/// one (the projection places exactly one at the head after a compaction).
fn previous_compaction_summary(context: &Context) -> Option<String> {
    let Some(Message::User(user)) = context.messages.first() else {
        return None;
    };
    let mut text = String::new();
    for block in &user.content {
        if let ContentBlock::Text(part) = block {
            text.push_str(&part.text);
        }
    }
    let rest = text.strip_prefix(prompts::COMPACTION_SUMMARY_PREFIX)?;
    let summary = rest.strip_suffix(prompts::COMPACTION_SUMMARY_SUFFIX)?;
    (!summary.trim().is_empty()).then(|| summary.to_owned())
}

#[cfg(test)]
mod tests {
    use super::*;
    use pir_ai_types::{AssistantMessage, StopReason};
    use std::sync::atomic::{AtomicUsize, Ordering};

    fn runtime() -> tokio::runtime::Runtime {
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("test runtime")
    }

    fn text_block(text: &str) -> ContentBlock {
        ContentBlock::Text(pir_ai_types::TextContent {
            text: text.to_owned(),
            text_signature: None,
        })
    }

    fn success_message(text: &str, total_tokens: u64) -> AssistantMessage {
        AssistantMessage {
            content: vec![text_block(text)],
            stop_reason: StopReason::Stop,
            usage: Usage {
                input: total_tokens / 2,
                output: total_tokens / 2,
                total_tokens,
                ..Default::default()
            },
            ..Default::default()
        }
    }

    /// The provider seam's delivery shape for an HTTP failure: `Ok` carrying a
    /// terminal `Error` stop reason, exactly what
    /// `crates/pir-core/src/coding_agent/print/compaction_hook.rs` produces.
    fn provider_error_message(text: &str) -> AssistantMessage {
        AssistantMessage {
            stop_reason: StopReason::Error,
            error_message: Some(text.to_owned()),
            ..Default::default()
        }
    }

    fn user_message(text: &str) -> Message {
        Message::User(pir_ai_types::UserMessage {
            role: pir_ai_types::UserRole::User,
            content: vec![text_block(text)],
            tools_added: None,
            tools_removed: None,
            timestamp: 1,
            sections: None,
        })
    }

    fn test_policy(max_retries: u32) -> pir_ai_types::util::AgentRetryPolicy {
        pir_ai_types::util::AgentRetryPolicy {
            max_retries,
            base_delay_ms: 0,
            max_agent_delay_ms: 0,
        }
    }

    /// `Model` has no `Default`; the tests declare the fields the compaction
    /// paths read and keep the rest at their neutral values.
    fn test_model(context_window: u64, max_tokens: u64) -> Model {
        Model {
            id: "mock-model".into(),
            name: "Mock".into(),
            api: "openai-completions".into(),
            provider: "mock".into(),
            base_url: "http://localhost".into(),
            reasoning: false,
            thinking_level_map: None,
            input: vec!["text".into()],
            cost: pir_ai_types::ModelCost {
                rates: pir_ai_types::ModelCostRates {
                    input: 0.0,
                    output: 0.0,
                    cache_read: 0.0,
                    cache_write: 0.0,
                },
                tiers: Vec::new(),
            },
            context_window,
            max_tokens,
            sampling_params: None,
            headers: None,
            thinking_token_budget_field: None,
            input_limits: None,
            prompt_cache: None,
            sampling_params_by_thinking_level: None,
            model_type: None,
            compat: None,
        }
    }

    fn observer() -> SummarizationRetryObserver {
        Arc::new(|_event| {})
    }

    /// ACC3-001: a retryable 429 delivered as `Ok(stop_reason = Error)` must be
    /// retried, not returned on the first attempt.
    #[test]
    fn retry_retries_ok_error_429_once_then_succeeds() {
        let calls = Arc::new(AtomicUsize::new(0));
        let complete: Arc<CompleteFn> = {
            let calls = Arc::clone(&calls);
            Arc::new(Box::new(move |_context| {
                let calls = Arc::clone(&calls);
                Box::pin(async move {
                    let attempt = calls.fetch_add(1, Ordering::SeqCst);
                    if attempt == 0 {
                        Ok(provider_error_message("HTTP 429: rate limited"))
                    } else {
                        Ok(success_message("SUMMARY", 30))
                    }
                })
            }))
        };
        let result = runtime().block_on(with_summarization_retry_policy(
            observer(),
            Some(test_policy(2)),
            None,
            complete_summarization_with_retry(
                &complete,
                summarizer_context_owned("<conversation>\nhi\n</conversation>".to_owned()),
            ),
        ));
        let response = result.expect("the retry succeeds");
        assert_eq!(response.stop_reason, StopReason::Stop);
        assert_eq!(calls.load(Ordering::SeqCst), 2, "429 must be retried once");
    }

    /// The retry budget is still honored: an always-429 summarizer fails after
    /// `max_retries` retries with the bare provider text (the caller adds
    /// exactly one "{label} failed:" prefix).
    #[test]
    fn retry_exhausts_budget_and_keeps_single_label() {
        let calls = Arc::new(AtomicUsize::new(0));
        let complete: Arc<CompleteFn> = {
            let calls = Arc::clone(&calls);
            Arc::new(Box::new(move |_context| {
                let calls = Arc::clone(&calls);
                Box::pin(async move {
                    calls.fetch_add(1, Ordering::SeqCst);
                    Ok(provider_error_message("HTTP 429: rate limited"))
                })
            }))
        };
        let error = runtime()
            .block_on(with_summarization_retry_policy(
                observer(),
                Some(test_policy(1)),
                None,
                complete_summarization_with_retry(
                    &complete,
                    summarizer_context_owned("<conversation>\nhi\n</conversation>".to_owned()),
                ),
            ))
            .expect_err("always-429 must fail after the retry budget");
        assert_eq!(calls.load(Ordering::SeqCst), 2, "one retry");
        assert_eq!(error, "HTTP 429: rate limited");
        assert!(
            !error.contains("Summarization failed:"),
            "the label is added once by the caller, not by the retry seam: {error}"
        );
    }

    /// A non-retryable provider error is still fail-fast: no retry attempts.
    #[test]
    fn retry_does_not_retry_non_retryable_ok_error() {
        let calls = Arc::new(AtomicUsize::new(0));
        let complete: Arc<CompleteFn> = {
            let calls = Arc::clone(&calls);
            Arc::new(Box::new(move |_context| {
                let calls = Arc::clone(&calls);
                Box::pin(async move {
                    calls.fetch_add(1, Ordering::SeqCst);
                    Ok(provider_error_message("HTTP 400: bad request"))
                })
            }))
        };
        let error = runtime()
            .block_on(with_summarization_retry_policy(
                observer(),
                Some(test_policy(3)),
                None,
                complete_summarization_with_retry(
                    &complete,
                    summarizer_context_owned("<conversation>\nhi\n</conversation>".to_owned()),
                ),
            ))
            .expect_err("400 is not retryable");
        assert_eq!(calls.load(Ordering::SeqCst), 1);
        assert_eq!(error, "HTTP 400: bad request");
    }

    /// ACC3-002: tokens billed by a chunk that succeeded are recorded even
    /// when a later chunk fails, so a failed compaction attempt does not
    /// vanish from session accounting.
    #[test]
    fn failed_chunked_summarization_records_partial_usage() {
        let calls = Arc::new(AtomicUsize::new(0));
        let complete: Arc<CompleteFn> = {
            let calls = Arc::clone(&calls);
            Arc::new(Box::new(move |_context| {
                let calls = Arc::clone(&calls);
                Box::pin(async move {
                    let attempt = calls.fetch_add(1, Ordering::SeqCst);
                    if attempt == 0 {
                        Ok(success_message("CHUNK SUMMARY", 100))
                    } else {
                        Ok(provider_error_message("HTTP 429: rate limited"))
                    }
                })
            }))
        };
        let model = test_model(8_000, 4_096);
        let config = CompactionConfig {
            enabled: true,
            reserve_tokens: 1_000,
            keep_recent_tokens: 500,
        };
        // Each 30 000-char message is an indivisible oversize chunk on its own,
        // so the span splits into several summarizer calls; the second call
        // fails with a retryable 429 and no retry budget.
        let messages: Vec<Message> = (0..4)
            .map(|index| user_message(&format!("{index}{}", "x".repeat(30_000))))
            .collect();
        let sink = summarization_usage_sink();
        let outcome = runtime().block_on(with_summarization_usage_sink(
            Arc::clone(&sink),
            with_summarization_retry_policy(
                observer(),
                Some(test_policy(0)),
                None,
                summarize_messages_chunked_span(
                    messages.as_slice(),
                    None,
                    None,
                    SummarizationStyle::History,
                    &model,
                    &config,
                    complete,
                ),
            ),
        ));
        assert!(outcome.is_err(), "chunk 2's 429 fails the attempt");
        let recorded = summarization_usage_total(&sink);
        assert_eq!(
            recorded.total_tokens, 100,
            "the successful chunk's billed usage must survive the later failure"
        );
    }

    /// The expiry guard: a window too small for the provider clamp's safety
    /// margin + framing + a usable summary budget is refused with a clear
    /// error instead of a `max_completion_tokens: 1` request.
    #[test]
    fn tiny_window_is_refused_with_clear_error() {
        assert!(chunking::summarizer_window_error(&test_model(4_000, 1_024)).is_some());
        assert!(chunking::summarizer_window_error(&test_model(8_000, 4_096)).is_none());
    }

    /// The request-time viability guard mirrors the provider clamp: the
    /// pre-fix 8 000-window / ~7 200-token-input request is refused instead of
    /// being silently clamped to one output token.
    #[test]
    fn request_guard_rejects_zero_output_room() {
        let huge_prompt = "x".repeat(28_800); // ~7 200 estimated tokens
        let context = summarizer_context_owned(huge_prompt);
        let error = summarizer_request_window_error_for(8_000, 4_096, &context)
            .expect("no output room at ~7 200 input tokens");
        assert!(error.contains("output token"), "{error}");
        let small = summarizer_context_owned("<conversation>\nhi\n</conversation>".to_owned());
        assert!(summarizer_request_window_error_for(8_000, 4_096, &small).is_none());
    }

    /// The extraction crate keeps a byte-identical copy of the projection's
    /// per-entry count rule (`pir_compaction::algorithm::projected_message_count`):
    /// the compaction algorithms cannot name `session_manager::projection`, but
    /// [`CutEntryRef::from_source`]'s `intrinsically_visible` reads exactly that
    /// rule. This pins the copy against the canonical function over every entry
    /// kind the rule branches on, so a divergence fails here instead of
    /// silently changing what a compaction cut treats as visible.
    #[test]
    fn projected_message_count_matches_projection_for_every_entry_kind() {
        use pir_ai_types::session::types::{
            BashExecutionRole, BranchSummaryEntry, CompactionEntry, ContextEditEntry,
            CustomMessageEntry, FileEntry, MessageEntry, StoredBashExecutionMessage, StoredMessage,
            StoredSystemMessage, SystemRole,
        };

        fn user_entry() -> FileEntry {
            FileEntry::Message(MessageEntry {
                id: "m1".to_owned(),
                parent_id: None,
                timestamp: String::new(),
                message: StoredMessage::User(pir_ai_types::UserMessage {
                    role: pir_ai_types::UserRole::User,
                    content: vec![text_block("hi")],
                    tools_added: None,
                    tools_removed: None,
                    sections: None,
                    timestamp: 0,
                }),
            })
        }

        fn bash_entry(excluded: Option<bool>) -> FileEntry {
            FileEntry::Message(MessageEntry {
                id: "b1".to_owned(),
                parent_id: None,
                timestamp: String::new(),
                message: StoredMessage::BashExecution(StoredBashExecutionMessage {
                    role: BashExecutionRole::BashExecution,
                    command: "echo hi".to_owned(),
                    output: "hi
"
                    .to_owned(),
                    exit_code: Some(0),
                    cancelled: false,
                    truncated: false,
                    full_output_path: None,
                    full_output_error: None,
                    timestamp: 0,
                    exclude_from_context: excluded,
                }),
            })
        }

        fn branch_entry(summary: &str) -> FileEntry {
            FileEntry::BranchSummary(BranchSummaryEntry {
                id: "br1".to_owned(),
                parent_id: None,
                timestamp: String::new(),
                from_id: "m1".to_owned(),
                summary: summary.to_owned(),
                details: None,
                usage: None,
                from_hook: None,
            })
        }

        fn compaction_entry(with_system: bool) -> FileEntry {
            FileEntry::Compaction(CompactionEntry {
                id: "k1".to_owned(),
                parent_id: None,
                timestamp: String::new(),
                summary: "summary".to_owned(),
                first_kept_entry_id: "m1".to_owned(),
                first_kept_entry_index: None,
                tokens_before: 10,
                details: None,
                usage: None,
                from_hook: None,
                system_message: with_system.then(|| StoredSystemMessage {
                    role: SystemRole::System,
                    content: "system".to_owned(),
                    sections: None,
                    tools_added: None,
                    tools_removed: None,
                    timestamp: 0,
                }),
            })
        }

        let custom_entry = FileEntry::CustomMessage(CustomMessageEntry {
            custom_type: "note".to_owned(),
            content: serde_json::json!("hello"),
            display: true,
            details: None,
            id: "c1".to_owned(),
            parent_id: None,
            timestamp: String::new(),
        });
        // `replacement: null` — the omission branch both copies must agree on.
        let omission = ContextEditEntry {
            id: "e1".to_owned(),
            parent_id: None,
            timestamp: String::new(),
            target_id: "m1".to_owned(),
            replacement: None,
        };

        let entries = vec![
            user_entry(),
            bash_entry(None),
            bash_entry(Some(false)),
            bash_entry(Some(true)),
            custom_entry,
            branch_entry(""),
            branch_entry("did things"),
            compaction_entry(false),
            compaction_entry(true),
        ];
        for entry in &entries {
            assert_eq!(
                pir_compaction::algorithm::projected_message_count(entry, None),
                crate::session_manager::projection::projected_message_count(entry, None),
                "no edit: {entry:?}"
            );
            assert_eq!(
                pir_compaction::algorithm::projected_message_count(entry, Some(&omission)),
                crate::session_manager::projection::projected_message_count(entry, Some(&omission)),
                "omitted: {entry:?}"
            );
        }
    }

    /// [`summarizer_context_owned`] wraps the serialized chunk in a user
    /// message built by the extraction crate's local twin of
    /// `session_manager::projection::user_text_message_owned`. This pins every
    /// field (including the timestamp) to the projection's constructor.
    #[test]
    fn summarizer_prompt_message_matches_projection() {
        let context = summarizer_context_owned("hello".to_owned());
        let Message::User(user) = &context.messages[0] else {
            panic!("the summarizer prompt is a user message");
        };
        assert_eq!(
            context.messages[0],
            crate::session_manager::projection::user_text_message("hello", user.timestamp)
        );
    }
}
