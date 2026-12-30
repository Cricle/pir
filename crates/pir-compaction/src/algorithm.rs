//! Pure compaction algorithms: the trigger predicate and cut-point selection
//! over projected session entries.
//!
//! Rust port of upstream
//! `packages/coding-agent/src/core/compaction/compaction.ts`
//! (`estimateProjectedContextTokens`, `shouldCompact`, `findProjectedCutPoint`).
//!
//! TOKEN ESTIMATION moved to `pir_ai_types::tokens` (re-exported through
//! `crate::compaction` for the historical paths): the request path's
//! `max_tokens` clamp needs the Unicode-aware estimator even when compaction is
//! compiled out, so the estimators cannot live behind the compaction feature.
//! The unit ladder (ASCII 1, CJK 4, emoji 8, other non-ASCII 2 quarter-tokens
//! per char; `tokens = ceil(units / 4)`, conservative `/ 3.5`) is documented
//! there and is unchanged.
//!
//! The cut point walks *projected* entries so omitted (context-edited)
//! entries and the newest-compaction-only rule are respected.

use std::sync::Arc;

use pir_ai_types::session::types::{ContextEditEntry, FileEntry, StoredMessage};
use pir_ai_types::{
    assistant_usage, calculate_context_tokens, ceil_units, estimate_message_units,
    message_timestamp, request_floor_prompt_units, request_floor_prompt_units_precomputed,
    system_describes_prompt, text_token_units, tool_declaration_units, ContentBlock, Context,
    Message, Model, Tool, Usage,
};

// The estimator surface re-exported at its historical `algorithm::` path, so a
// `crate::compaction::algorithm::estimate_*` reference keeps resolving even
// though the implementation now lives in `pir_ai_types::tokens`.
pub use pir_ai_types::{
    add_request_prompt_prefix, char_token_units, estimate_context_tokens,
    estimate_context_tokens_conservative, estimate_context_tokens_over, estimate_message_tokens,
    estimate_message_tokens_conservative, estimate_prompt_tokens,
    estimate_prompt_tokens_conservative, estimate_request_context_tokens,
    estimate_request_context_tokens_conservative, estimate_request_messages_tokens,
    estimate_request_messages_tokens_floor, estimate_text_tokens,
    estimate_text_tokens_conservative, ContextUsageEstimate, MessageSequence, CHARS_PER_TOKEN,
    CONSERVATIVE_CHARS_PER_TOKEN, ESTIMATED_IMAGE_CHARS,
};

// ============================================================================
// Configuration (owned by `pir_ai_types::tokens` so it survives the feature)
// ============================================================================

pub use pir_ai_types::{CompactionConfig, CompactionResult};

/// Check whether compaction should trigger for this context and model
/// (upstream `shouldCompact`): `contextTokens > contextWindow - reserveTokens`.
///
/// The estimate is the FULL request under upstream pi's COMPACTION weight
/// ([`pir_ai_types::estimate_request_context_tokens_pi`]): `chars / 4` per
/// message with CJK counted like ASCII, exactly `compaction/compaction.ts`'s
/// `estimateTokens`. The Unicode-aware estimator stays on the request path
/// (the `max_tokens` clamp and the context-usage display), so compaction fires
/// when pi would, not four times earlier on a CJK transcript.
pub fn should_compact(context: &Context, model: &Model, config: &CompactionConfig) -> bool {
    pir_ai_types::should_compact_tokens(
        pir_ai_types::estimate_request_context_tokens_pi(context).tokens,
        model.context_window,
        config.reserve_tokens,
        config.enabled,
    )
}

/// [`should_compact`] over a precomputed token count (upstream
/// `shouldCompact(contextTokens, contextWindow, settings)`).
pub fn should_compact_tokens(
    context_tokens: u64,
    context_window: u64,
    config: &CompactionConfig,
) -> bool {
    pir_ai_types::should_compact_tokens(
        context_tokens,
        context_window,
        config.reserve_tokens,
        config.enabled,
    )
}

/// [`estimate_request_projected_context_tokens`] ignoring any usage record.
///
/// Same single-count rule as [`estimate_request_messages_tokens_floor`]
/// (PIR-BIN-070): the newest projected system message is charged in full
/// (`estimate_message_units` includes its `toolsAdded`), and the out-of-band
/// prompt contributes only what that message does not already describe.
pub fn estimate_request_projected_context_tokens_floor<E: ProjectedEntry>(
    projected: &[E],
    system_prompt: Option<&str>,
    tools: Option<&[Tool]>,
) -> u64 {
    let mut units = 0u64;
    let mut current_system: Option<&Message> = None;
    let mut current_system_units = 0u64;
    for entry in projected {
        for message in entry.messages() {
            if matches!(message, Message::System(_)) {
                // Only the newest system message is live prompt state; older
                // checkpoint replays are history (see `content_token_units`).
                current_system = Some(message);
                current_system_units = estimate_message_units(message);
            } else {
                units = units.saturating_add(estimate_message_units(message));
            }
        }
    }
    ceil_units(units.saturating_add(current_system_units).saturating_add(
        request_floor_prompt_units(current_system, system_prompt, tools),
    ))
}

// ============================================================================
// Projected entries (light view for cut-point selection)
// ============================================================================

/// Re-exported from the shared projection types: `SessionManager`'s
/// `projection_entry_meta` returns it, so the type belongs to the session data
/// plane, not to the compaction algorithms.
pub use pir_ai_types::session::{PathEntry, PathEntryMeta, PathEntryShared};

/// Number of model-visible messages an entry contributes, computed WITHOUT
/// materializing them.
///
/// VERBATIM copy of `pir-session`'s
/// `session_manager::projection::projected_message_count` (the canonical copy
/// the live projection uses; it stays there because the session data plane
/// owns it). The algorithms need exactly one call of it —
/// [`CutEntryRef::from_source`] with no edit — so the extraction crate keeps a
/// twin rather than depend on the session store. `pir-session`'s
/// `compaction::tests::projected_message_count_matches_projection_for_every_entry_kind`
/// pins the two over every entry kind, so drift is a test failure, not a
/// silent behavior change.
pub fn projected_message_count(entry: &FileEntry, edit: Option<&ContextEditEntry>) -> usize {
    let base = match entry {
        FileEntry::Message(inner) => match &inner.message {
            // Must mirror `session_entry_to_context_messages` (see the
            // contract above): an excluded bash record contributes nothing.
            StoredMessage::BashExecution(bash) if bash.excluded() => 0,
            _ => 1,
        },
        FileEntry::CustomMessage(_) => 1,
        FileEntry::BranchSummary(inner) => usize::from(!inner.summary.is_empty()),
        FileEntry::Compaction(inner) => {
            if inner.system_message.is_some() {
                2
            } else {
                1
            }
        }
        _ => 0,
    };
    match edit {
        // `replacement: null` omits the target from context entirely.
        Some(edit) if edit.replacement.is_none() => 0,
        _ => base,
    }
}

/// The metadata half of a projection: the raw entry plus the NUMBER of
/// model-visible messages it contributes.
///
/// Implemented by `pir-session`'s `projection_types::ProjectionEntryMeta` —
/// the session data plane owns that struct (it is what `SessionManager::projection_entry_meta`
/// returns), so the algorithms here take the behaviour, not the type. The same
/// impl satisfies every call site unchanged.
pub trait CutEntryMeta {
    /// The raw append-only entry this contribution came from.
    fn source_entry(&self) -> &Arc<FileEntry>;
    /// Model-visible message count this entry contributes (may be zero).
    fn message_count(&self) -> usize;
}

/// A MATERIALIZED projection entry: the raw entry plus the slice of the
/// projection's aggregate message list it owns.
///
/// Implemented by `pir-session`'s `projection_types::ProjectedSessionEntry`
/// (see [`CutEntryMeta`] for why the algorithms borrow the behaviour instead of
/// naming the type).
pub trait ProjectionEntrySource {
    /// The raw append-only entry this contribution came from.
    fn source_entry(&self) -> &Arc<FileEntry>;
    /// This entry's messages, sliced out of the projection's aggregate list.
    fn messages_in<'a>(&self, projection_messages: &'a [Message]) -> &'a [Message];
}

/// The borrowed cut basis over `live` (the context the loop is about to
/// send, or the session projection's own message list): one [`CutEntryRef`] per
/// entry, sliced by the recorded counts, plus one synthetic reference per
/// message left over at the end (the run's not-yet-projected tail, exactly the
/// entries [`materialize_projected_tail`] synthesizes).
pub fn projection_cut_refs<'a, M: CutEntryMeta>(
    metas: &'a [M],
    live: &'a [Message],
) -> Vec<CutEntryRef<'a>> {
    // A checkpoint's stored system-message replay is part of the session
    // PROJECTION's message list, but the in-memory context a successful
    // compaction returns is only `[summary, retained tail]`: it never
    // replays the checkpoint system message (that replay restores prompt
    // state on a RESUME). When the metadata came from the session
    // projection and `live` is such a rebuilt context, the checkpoint
    // entry's leading count would swallow the first retained message and
    // shift every later entry's range by one. Drop that one contribution
    // for this call so the entry ranges stay aligned with `live`.
    let skip_leading_replay = metas.first().is_some_and(|meta| {
        meta.message_count() > 1
            && matches!(
                meta.source_entry().as_ref(),
                FileEntry::Compaction(compaction) if compaction.system_message.is_some()
            )
            && !matches!(live.first(), Some(Message::System(_)))
    });
    let mut refs: Vec<CutEntryRef<'a>> = Vec::with_capacity(metas.len());
    let mut index = 0usize;
    for (position, meta) in metas.iter().enumerate() {
        let count = if position == 0 && skip_leading_replay {
            meta.message_count() - 1
        } else {
            meta.message_count()
        };
        let end = index.saturating_add(count).min(live.len());
        refs.push(CutEntryRef::from_source(
            meta.source_entry(),
            &live[index.min(end)..end],
        ));
        index = end;
    }
    refs.extend(live[index..].iter().map(CutEntryRef::from_message));
    refs
}

/// A projection entry reduced to what cut-point selection and preparation
/// need (the projection's `sourceEntry` plus its projected messages).
#[derive(Debug, Clone, Default, PartialEq)]
pub struct CutEntry {
    /// Session entry id; `None` for messages not yet persisted to the session
    /// (e.g. the current turn's streamed messages).
    pub id: Option<String>,
    pub is_compaction: bool,
    /// Compaction entry summary text (`None` for other entries).
    pub compaction_summary: Option<String>,
    /// Compaction entry details object + `fromHook` (for file-op carry-over).
    pub compaction_details: Option<serde_json::Value>,
    pub compaction_from_hook: bool,
    pub is_context_edit: bool,
    pub context_edit_target_id: Option<String>,
    /// context_edit whose replacement is non-null.
    pub has_replacement: bool,
    /// `sessionEntryToContextMessages(entry).len() > 0 && !context_edit`
    /// (upstream `isIntrinsicallyVisible`).
    pub intrinsically_visible: bool,
    /// Source entry is a message entry with an assistant-role message
    /// (upstream's omitted recovery-attempt detection).
    pub is_assistant: bool,
    /// Model-visible messages after context edits.
    pub messages: Vec<Message>,
}

/// The entry metadata + message view cut-point selection, estimation, and
/// preparation work on.
///
/// Implemented by the owning [`CutEntry`] (the public, materialized shape) and
/// by the borrowed [`CutEntryRef`] — ONE implementation of every algorithm for
/// both, so the session paths can run the whole compaction pipeline over
/// borrowed slices of the live context instead of materializing a second
/// transcript-sized copy of it.
pub trait ProjectedEntry {
    fn id(&self) -> Option<&str>;
    fn is_compaction(&self) -> bool;
    fn compaction_summary(&self) -> Option<&str>;
    fn compaction_details(&self) -> Option<&serde_json::Value>;
    fn compaction_from_hook(&self) -> bool;
    fn is_context_edit(&self) -> bool;
    fn context_edit_target_id(&self) -> Option<&str>;
    fn has_replacement(&self) -> bool;
    fn intrinsically_visible(&self) -> bool;
    fn is_assistant(&self) -> bool;
    /// Model-visible messages after context edits (possibly empty).
    fn messages(&self) -> &[Message];

    /// A message that may bound a retained tail (upstream
    /// `isCutPointMessage`): never tool results, which must follow their
    /// tool call.
    fn is_cut_point(&self) -> bool {
        !self.is_compaction() && self.messages().iter().any(is_cut_point_message)
    }

    /// Whether any of the entry's messages starts a turn (upstream
    /// `isTurnStartMessage`).
    fn is_turn_start(&self) -> bool {
        !self.is_compaction() && self.messages().iter().any(is_turn_start_message)
    }
}

/// Borrowed twin of [`CutEntry`]: same metadata, but the messages are a slice
/// of the caller's conversation — building one costs no message clone.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct CutEntryRef<'a> {
    pub id: Option<&'a str>,
    pub is_compaction: bool,
    pub compaction_summary: Option<&'a str>,
    pub compaction_details: Option<&'a serde_json::Value>,
    pub compaction_from_hook: bool,
    pub is_context_edit: bool,
    pub context_edit_target_id: Option<&'a str>,
    pub has_replacement: bool,
    pub intrinsically_visible: bool,
    pub is_assistant: bool,
    pub messages: &'a [Message],
}

impl<'a> ProjectedEntry for CutEntryRef<'a> {
    fn id(&self) -> Option<&str> {
        self.id
    }
    fn is_compaction(&self) -> bool {
        self.is_compaction
    }
    fn compaction_summary(&self) -> Option<&str> {
        self.compaction_summary
    }
    fn compaction_details(&self) -> Option<&serde_json::Value> {
        self.compaction_details
    }
    fn compaction_from_hook(&self) -> bool {
        self.compaction_from_hook
    }
    fn is_context_edit(&self) -> bool {
        self.is_context_edit
    }
    fn context_edit_target_id(&self) -> Option<&str> {
        self.context_edit_target_id
    }
    fn has_replacement(&self) -> bool {
        self.has_replacement
    }
    fn intrinsically_visible(&self) -> bool {
        self.intrinsically_visible
    }
    fn is_assistant(&self) -> bool {
        self.is_assistant
    }
    fn messages(&self) -> &[Message] {
        self.messages
    }
}

impl<'a> CutEntryRef<'a> {
    /// Borrow the light view of one RAW session entry plus the messages it
    /// contributes (a slice of the live context at the entry's position).
    pub fn from_source(source: &'a FileEntry, messages: &'a [Message]) -> CutEntryRef<'a> {
        let (is_compaction, compaction_summary, compaction_details, compaction_from_hook) =
            match source {
                FileEntry::Compaction(compaction) => (
                    true,
                    Some(compaction.summary.as_str()),
                    compaction.details.as_ref(),
                    compaction.from_hook.unwrap_or(false),
                ),
                _ => (false, None, None, false),
            };
        let (is_context_edit, context_edit_target_id, has_replacement) = match source {
            FileEntry::ContextEdit(edit) => (
                true,
                Some(edit.target_id.as_str()),
                edit.replacement.is_some(),
            ),
            _ => (false, None, false),
        };
        let is_assistant = match source {
            FileEntry::Message(inner) => matches!(&inner.message, StoredMessage::Assistant(_)),
            _ => false,
        };
        CutEntryRef {
            id: source.id(),
            is_compaction,
            compaction_summary,
            compaction_details,
            compaction_from_hook,
            is_context_edit,
            context_edit_target_id,
            has_replacement,
            intrinsically_visible: !is_context_edit
                && projected_message_count(source, None) > 0,
            is_assistant,
            messages,
        }
    }

    /// Borrow the light view of one projected session entry: the metadata is
    /// derived from the shared source entry and the messages are the entry's
    /// range inside `projection_messages` — no clone at all.
    pub fn from_projection<E: ProjectionEntrySource + ?Sized>(
        entry: &'a E,
        projection_messages: &'a [Message],
    ) -> CutEntryRef<'a> {
        Self::from_source(entry.source_entry(), entry.messages_in(projection_messages))
    }

    /// Borrow the light view for one message not backed by a session entry
    /// (the not-yet-persisted tail of the live context).
    pub fn from_message(message: &'a Message) -> CutEntryRef<'a> {
        CutEntryRef {
            id: None,
            is_compaction: false,
            compaction_summary: None,
            compaction_details: None,
            compaction_from_hook: false,
            is_context_edit: false,
            context_edit_target_id: None,
            has_replacement: false,
            intrinsically_visible: true,
            is_assistant: matches!(message, Message::Assistant(_)),
            messages: std::slice::from_ref(message),
        }
    }
}

impl ProjectedEntry for CutEntry {
    fn id(&self) -> Option<&str> {
        self.id.as_deref()
    }
    fn is_compaction(&self) -> bool {
        self.is_compaction
    }
    fn compaction_summary(&self) -> Option<&str> {
        self.compaction_summary.as_deref()
    }
    fn compaction_details(&self) -> Option<&serde_json::Value> {
        self.compaction_details.as_ref()
    }
    fn compaction_from_hook(&self) -> bool {
        self.compaction_from_hook
    }
    fn is_context_edit(&self) -> bool {
        self.is_context_edit
    }
    fn context_edit_target_id(&self) -> Option<&str> {
        self.context_edit_target_id.as_deref()
    }
    fn has_replacement(&self) -> bool {
        self.has_replacement
    }
    fn intrinsically_visible(&self) -> bool {
        self.intrinsically_visible
    }
    fn is_assistant(&self) -> bool {
        self.is_assistant
    }
    fn messages(&self) -> &[Message] {
        &self.messages
    }
}

impl CutEntry {
    /// Build the light view from a projected session entry (OWNED twin; the
    /// session paths use [`CutEntryRef::from_projection`], which clones
    /// nothing).
    pub fn from_projection<E: ProjectionEntrySource + ?Sized>(
        entry: &E,
        projection_messages: &[Message],
    ) -> Self {
        let borrowed = CutEntryRef::from_projection(entry, projection_messages);
        Self {
            id: borrowed.id.map(str::to_owned),
            is_compaction: borrowed.is_compaction,
            compaction_summary: borrowed.compaction_summary.map(str::to_owned),
            compaction_details: borrowed.compaction_details.cloned(),
            compaction_from_hook: borrowed.compaction_from_hook,
            is_context_edit: borrowed.is_context_edit,
            context_edit_target_id: borrowed.context_edit_target_id.map(str::to_owned),
            has_replacement: borrowed.has_replacement,
            intrinsically_visible: borrowed.intrinsically_visible,
            is_assistant: borrowed.is_assistant,
            messages: borrowed.messages.to_vec(),
        }
    }

    /// Synthesize the light view for a message not backed by a session entry.
    pub fn from_message(message: Message) -> Self {
        let is_assistant = matches!(message, Message::Assistant(_));
        Self {
            intrinsically_visible: true,
            is_assistant,
            messages: vec![message],
            ..Self::default()
        }
    }

    /// A message that may bound a retained tail (the inherent twin of
    /// [`ProjectedEntry::is_cut_point`], kept for the public pre-trait shape).
    pub fn is_cut_point(&self) -> bool {
        <Self as ProjectedEntry>::is_cut_point(self)
    }

    /// Whether any of the entry's messages starts a turn (the inherent twin of
    /// [`ProjectedEntry::is_turn_start`]).
    pub fn is_turn_start(&self) -> bool {
        <Self as ProjectedEntry>::is_turn_start(self)
    }
}

/// A message that may bound a retained tail (upstream `isCutPointMessage`):
/// never tool results, which must follow their tool call.
pub fn is_cut_point_message(message: &Message) -> bool {
    matches!(message, Message::User(_) | Message::Assistant(_))
}

/// A message that starts a turn (upstream `isTurnStartMessage`).
pub fn is_turn_start_message(message: &Message) -> bool {
    matches!(message, Message::User(_))
}

// ============================================================================
// Cut point selection (upstream `findProjectedCutPoint`)
// ============================================================================

/// Result of cut-point selection (upstream `CutPointResult`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CutPointResult {
    /// Index of the first entry to keep.
    pub first_kept_entry_index: usize,
    /// Index of the user message that starts the turn being split, or `-1`
    /// when not splitting.
    pub turn_start_index: i64,
    /// Whether this cut splits a turn (cut point is not a user message).
    pub is_split_turn: bool,
}

/// Find the cut point over PROJECTED entries that keeps approximately
/// `keep_recent_tokens` (upstream `findProjectedCutPoint`).
///
/// Only considers entries between `start_index` and `end_index` (exclusive).
/// The trailing-tool-results-over-budget fallback cuts at the LAST valid cut
/// point, not the first message; a closed suffix of an omitted recovery
/// attempt plus its context edits advances the cut one entry further.
pub fn find_projected_cut_point<E: ProjectedEntry>(
    entries: &[E],
    start_index: usize,
    end_index: usize,
    keep_recent_tokens: u64,
) -> CutPointResult {
    let cut_points: Vec<usize> = (start_index..end_index)
        .filter(|index| entries[*index].is_cut_point())
        .collect();

    if cut_points.is_empty() {
        return CutPointResult {
            first_kept_entry_index: start_index,
            turn_start_index: -1,
            is_split_turn: false,
        };
    }

    // Walk backwards from newest, accumulating estimated sizes.
    let mut accumulated_tokens: u64 = 0;
    let mut exceeded_budget = false;
    let mut cut_index = cut_points[0];
    for index in (start_index..end_index).rev() {
        let entry = &entries[index];
        // Only conversation messages budget the retained tail. System messages
        // are prompt state: they are excluded from the summarized spans
        // (`span_messages`) and replayed by the checkpoint, so charging
        // their (declaration-heavy) size to `keep_recent_tokens` moved the cut
        // past a turn start and turned a plain history checkpoint into a
        // spurious split turn.
        let message_tokens: u64 = entry
            .messages()
            .iter()
            .filter(|message| !matches!(message, Message::System(_)))
            .map(pir_ai_types::estimate_message_tokens_pi)
            .sum();
        if message_tokens == 0 {
            continue;
        }
        accumulated_tokens = accumulated_tokens.saturating_add(message_tokens);
        if accumulated_tokens >= keep_recent_tokens {
            exceeded_budget = true;
            // Prefer the closest valid cut point at or after this entry. If
            // trailing tool results exceed the budget by themselves, keep
            // their preceding assistant tool call instead of falling back to
            // the first message.
            cut_index = cut_points
                .iter()
                .copied()
                .find(|candidate| *candidate >= index)
                .unwrap_or(cut_points[cut_points.len() - 1]);
            break;
        }
    }

    // A recovery attempt and its omission edits are context-invisible after
    // the last visible input. Advance only for a closed suffix containing an
    // omitted assistant attempt; arbitrary metadata must not move the cut
    // past unsent input.
    let suffix = &entries[(cut_index + 1).min(end_index)..end_index];
    let is_intrinsically_visible =
        |entry: &E| !entry.is_context_edit() && entry.intrinsically_visible();
    let is_omitted = |entry: &E| is_intrinsically_visible(entry) && entry.messages().is_empty();
    let omitted_suffix_ids: std::collections::HashSet<&str> = suffix
        .iter()
        .filter(|entry| is_omitted(entry))
        .filter_map(|entry| entry.id())
        .collect();
    let has_external_replacement = suffix.iter().any(|entry| {
        entry.is_context_edit()
            && entry.has_replacement()
            && entry
                .context_edit_target_id()
                .is_none_or(|target| !omitted_suffix_ids.contains(target))
    });
    let is_recovery_omission_suffix = exceeded_budget
        && !has_external_replacement
        && suffix
            .iter()
            .any(|entry| entry.is_assistant() && is_omitted(entry))
        && suffix.iter().all(|entry| {
            !entry.is_compaction() && (!is_intrinsically_visible(entry) || is_omitted(entry))
        });
    if is_recovery_omission_suffix {
        cut_index += 1;
    }

    // Scan backwards from the cut to include adjacent metadata entries that do
    // not affect context.
    while cut_index > start_index {
        let previous = &entries[cut_index - 1];
        if previous.is_compaction() || !previous.messages().is_empty() {
            break;
        }
        cut_index -= 1;
    }

    let starts_turn = entries[cut_index].is_turn_start();
    let turn_start_index = if starts_turn {
        -1
    } else {
        find_projected_turn_start_index(entries, cut_index, start_index)
    };
    CutPointResult {
        first_kept_entry_index: cut_index,
        turn_start_index,
        is_split_turn: !starts_turn && turn_start_index != -1,
    }
}

/// Find the context-visible turn-start entry at or before `entry_index`
/// (upstream `findProjectedTurnStartIndex`).
pub fn find_projected_turn_start_index<E: ProjectedEntry>(
    entries: &[E],
    entry_index: usize,
    start_index: usize,
) -> i64 {
    for index in (start_index..=entry_index.min(entries.len().saturating_sub(1))).rev() {
        if entries[index].is_turn_start() {
            return index as i64;
        }
    }
    -1
}

// ============================================================================
// Projected context estimation (upstream `estimateProjectedContextTokens`)
// ============================================================================

/// Estimate projected context without trusting usage captured before a later
/// edit or compaction (upstream `estimateProjectedContextTokens`).
///
/// `branch_entries` is the raw leaf path the projection was built from: when
/// the last assistant usage lies at or before the newest compaction/context
/// edit, the usage is stale and the estimate falls back to per-message
/// character estimation (including the current system message).
pub fn estimate_projected_context_tokens<E: ProjectedEntry, P: PathEntry>(
    projected: &[E],
    branch_entries: &[P],
) -> ContextUsageEstimate {
    estimate_projected_context_tokens_with_tail(projected, &[], branch_entries)
}

/// [`estimate_projected_context_tokens`] plus the request's out-of-band
/// leading prompt (`system_prompt` + `tools`) when the estimate carries no
/// usage record. This is the compaction-threshold estimator over a projection:
/// a transcript without a usage record would otherwise omit the prompt from
/// the trigger check.
pub fn estimate_request_projected_context_tokens<E: ProjectedEntry, P: PathEntry>(
    projected: &[E],
    branch_entries: &[P],
    system_prompt: Option<&str>,
    tools: Option<&[Tool]>,
) -> ContextUsageEstimate {
    let mut estimate = estimate_projected_context_tokens(projected, branch_entries);
    add_request_prompt_prefix(&mut estimate, system_prompt, tools);
    estimate
}

/// [`estimate_projected_context_tokens`] over a projection PLUS the live
/// context tail that is not yet part of the projection (the current run's
/// messages after the prompt-start snapshot): the borrowed twin the threshold
/// hook uses, so the threshold check costs no message/entry clone and the
/// materialization ([`materialize_projected_tail`]) is deferred until the
/// check actually decides to compact.
///
/// Equivalent to calling [`estimate_projected_context_tokens`] on
/// `projected` extended with one synthetic message entry per tail message (the
/// shape [`materialize_projected_tail`] builds): a usage message inside the
/// tail maps to no entry id (`None`), exactly like the synthetic entries'
/// [`CutEntry::id`].
pub fn estimate_projected_context_tokens_with_tail<E: ProjectedEntry, P: PathEntry>(
    projected: &[E],
    tail: &[Message],
    branch_entries: &[P],
) -> ContextUsageEstimate {
    // The virtual concatenation, as borrowed references (no message clone).
    let mut refs: Vec<&Message> = Vec::with_capacity(
        projected
            .iter()
            .map(|entry| entry.messages().len())
            .sum::<usize>()
            + tail.len(),
    );
    for entry in projected {
        refs.extend(entry.messages().iter());
    }
    refs.extend(tail.iter());
    let estimate = estimate_context_tokens_over(refs.as_slice(), false);
    if let Some(usage_index) = estimate.last_usage_index {
        // Map the usage message back to its projected entry id. A usage inside
        // the tail walks past every projected entry and stays `None`; such a
        // record is NEWER than every projected/branch entry, so it can never
        // be invalidated by a compaction/context edit later in the branch and
        // must be trusted (upstream `estimateContextTokens(projection.messages)`
        // has no tail: the in-run assistant is already a projected entry).
        let projected_message_count: usize =
            projected.iter().map(|entry| entry.messages().len()).sum();
        let mut message_index = 0usize;
        let mut usage_entry_id: Option<&str> = None;
        for entry in projected {
            let next = message_index + entry.messages().len();
            if usage_index < next {
                usage_entry_id = entry.id();
                break;
            }
            message_index = next;
        }
        let usage_in_tail = usage_index >= projected_message_count;

        let usage_entry_index = usage_entry_id.and_then(|id| {
            branch_entries
                .iter()
                .position(|entry| entry.id() == Some(id))
        });
        let latest_invalidating_index = branch_entries
            .iter()
            .rposition(|entry| entry.is_context_edit() || entry.is_compaction());
        let usage_index_i64 = usage_entry_index.map_or(-1, |index| index as i64);
        let latest_i64 = latest_invalidating_index.map_or(-1, |index| index as i64);
        // A synthetic (id-less) basis has no branch identity to compare: when
        // the caller supplied no path metadata (ephemeral/no-session run)
        // there is no compaction/context edit that could invalidate it.
        let synthetic_basis = usage_entry_id.is_none() && branch_entries.is_empty();
        if usage_in_tail || usage_index_i64 > latest_i64 || synthetic_basis {
            return estimate;
        }
    }

    // Stale (or no) usage: estimate every message, plus the current system
    // message, with the shared Unicode-aware estimator.
    let mut tokens = current_system_units(projected, tail).map_or(0, ceil_units);
    for message in &refs {
        if !matches!(message, Message::System(_)) {
            tokens = tokens.saturating_add(estimate_message_tokens(message));
        }
    }
    ContextUsageEstimate {
        tokens,
        usage_tokens: 0,
        trailing_tokens: tokens,
        last_usage_index: None,
    }
}

/// Quarter-token weight of the CURRENT system message over the projection +
/// tail sequence (the last `Message::System`): its text blocks joined with
/// `"\n"`, exactly the text
/// `session_manager::projection::current_system_message` builds from a
/// materialized slice. The materializing twin needs the owned slice this
/// borrowed estimator avoids building, so the join is reproduced here (only
/// the estimated weight is consumed).
fn current_system_units<E: ProjectedEntry>(projected: &[E], tail: &[Message]) -> Option<u64> {
    let mut system: Option<&Message> = None;
    for message in projected
        .iter()
        .flat_map(|entry| entry.messages().iter())
        .chain(tail)
    {
        if matches!(message, Message::System(_)) {
            system = Some(message);
        }
    }
    system.map(system_text_join_units)
}

/// Quarter-token weight of a system message's text blocks joined with `"\n"`
/// ([`current_system_units`]'s join value): the blocks' weights summed plus
/// `texts - 1` separator characters. [`text_token_units`] is a per-character
/// sum and a newline is one ASCII unit, so this is exactly the joined string's
/// weight — with no intermediate `String` and no second scan of the copy.
fn system_text_join_units(message: &Message) -> u64 {
    let Message::System(system) = message else {
        return 0;
    };
    let mut units = 0u64;
    let mut texts = 0u64;
    for block in &system.content {
        if let ContentBlock::Text(text) = block {
            units = units.saturating_add(text_token_units(&text.text));
            texts = texts.saturating_add(1);
        }
    }
    if texts == 0 {
        0
    } else {
        units.saturating_add(texts - 1)
    }
}

/// BOTH numbers the per-request compaction trigger decides with, from ONE
/// traversal of `projected` (+ `tail`): the value of
/// [`estimate_request_projected_context_tokens`] over the same basis (the tail
/// seen exactly like [`estimate_projected_context_tokens_with_tail`] sees it)
/// and the value of [`estimate_request_projected_context_tokens_floor`],
/// returned as `(usage_grounded, floor)`.
///
/// `compaction::should_compact_request_refs` (in `pir-session`) uses this instead of
/// calling the two estimators separately (PIR-BIN-095): the transcript's
/// per-message weight is computed once per request (the floor already walks
/// every message; the usage-grounded estimate re-walked the transcript after
/// it), the leading prompt's text and the JSON-serialized tool declarations
/// are weighed at most once and only when a branch consumes them, no
/// `Vec<&Message>` view is materialized, and the two branch lookups travel in
/// one backward pass. The numbers are identical to the two public estimators —
/// pinned by `p21_bin095_pair_matches_the_public_estimators`.
///
/// Tail semantics: the public floor has no tail parameter (it walks
/// `projected` only), while the est's stale path sees the newest system
/// message over `projected` PLUS `tail`; the two are tracked separately, so
/// this stays exact for a caller that passes a tail.
#[doc(hidden)] // internal seam of `should_compact_request_refs`; tests pin the equality
pub fn estimate_request_projected_context_tokens_pair<E: ProjectedEntry, P: PathEntry>(
    projected: &[E],
    tail: &[Message],
    branch_entries: &[P],
    system_prompt: Option<&str>,
    tools: Option<&[Tool]>,
) -> (u64, u64) {
    let projected_message_count: usize = projected.iter().map(|entry| entry.messages().len()).sum();

    // One traversal. Every number below is a running sum over the per-message
    // weights (`estimate_message_units` is the only expensive per-message
    // step, and it runs exactly once per message):
    //  * `floor_units`         — Σ units over NON-system projected messages
    //                            (the floor rounds that sum once);
    //  * `floor_system_units`  — the newest PROJECTED system message's units;
    //  * `stale_system_message`— the newest system message over projection +
    //                            tail (the stale path charges its JOINED TEXT,
    //                            see `system_text_join_units`);
    //  * `stale_ceil_units`    — Σ ceil(units) over non-system messages (the
    //                            stale path rounds PER MESSAGE);
    //  * `trailing_ceil_units` — Σ ceil(units) over the messages after the
    //                            newest ACCEPTED usage record;
    //  * `usage_info`          — that record, under the same forward timestamp
    //                            guard as `last_assistant_usage_info`.
    let mut floor_units = 0u64;
    let mut floor_system_units = 0u64;
    let mut stale_ceil_units = 0u64;
    let mut trailing_ceil_units = 0u64;
    let mut floor_system_message: Option<&Message> = None;
    let mut stale_system_message: Option<&Message> = None;
    let mut usage_info: Option<(usize, &Usage)> = None;
    let mut latest_prefix_timestamp = 0u64;
    for (index, message) in projected
        .iter()
        .flat_map(|entry| entry.messages().iter())
        .chain(tail.iter())
        .enumerate()
    {
        let units = estimate_message_units(message);
        if matches!(message, Message::System(_)) {
            // The stale path charges the NEWEST system message (over
            // projection + tail) by its joined TEXT only — no sections, no
            // `toolsAdded`, exactly `current_system_units`' rule. The floor
            // needs the full message and only ever sees the newest PROJECTED
            // one (its public entry point has no tail).
            stale_system_message = Some(message);
            if index < projected_message_count {
                floor_system_message = Some(message);
                floor_system_units = units;
            }
        } else {
            // The content floor walks `projected` ONLY — its public entry
            // point has no tail (a tail message is not-yet-projected state).
            // The stale path walks the whole projection + tail.
            if index < projected_message_count {
                floor_units = floor_units.saturating_add(units);
            }
            stale_ceil_units = stale_ceil_units.saturating_add(ceil_units(units));
        }
        // Same forward guard as `last_assistant_usage_info`: a usage only
        // applies when its timestamp is at least the newest prefix timestamp
        // seen so far, and only NON-system messages advance that prefix
        // timestamp. A rejected usage is still an ordinary message after the
        // accepted record, so it stays in the trailing sum.
        let timestamp = message_timestamp(message);
        if let Some(usage) =
            assistant_usage(message).filter(|_| timestamp >= latest_prefix_timestamp)
        {
            usage_info = Some((index, usage));
            trailing_ceil_units = 0;
        } else if usage_info.is_some() {
            trailing_ceil_units = trailing_ceil_units.saturating_add(ceil_units(units));
        }
        if !matches!(message, Message::System(_)) {
            latest_prefix_timestamp = latest_prefix_timestamp.max(timestamp);
        }
    }

    // The usage-grounded estimate: `estimate_context_tokens_over`'s usage
    // branch (the usage record plus the per-message-rounded messages after it)
    // plus `estimate_projected_context_tokens_with_tail`'s stale-usage
    // invalidation against the branch.
    let mut has_usage = false;
    let mut estimated = 0u64;
    if let Some((usage_index, usage)) = usage_info {
        estimated = calculate_context_tokens(usage).saturating_add(trailing_ceil_units);
        has_usage = true;
        // Map the usage message back to its projected entry id (a usage inside
        // the tail maps to no entry id) — the same walk the borrowed estimator
        // runs.
        let mut message_index = 0usize;
        let mut usage_entry_id: Option<&str> = None;
        for entry in projected {
            let next = message_index + entry.messages().len();
            if usage_index < next {
                usage_entry_id = entry.id();
                break;
            }
            message_index = next;
        }
        // ONE backward pass yields both branch facts: `usage_entry_index` ends
        // at the FIRST index carrying the usage entry id (the last assignment
        // wins while walking backwards, matching `position`) and
        // `latest_invalidating_index` is the first match from the end,
        // matching `rposition`.
        let mut usage_entry_index: Option<usize> = None;
        let mut latest_invalidating_index: Option<usize> = None;
        for (index, entry) in branch_entries.iter().enumerate().rev() {
            if usage_entry_id.is_some() && entry.id() == usage_entry_id {
                usage_entry_index = Some(index);
            }
            if latest_invalidating_index.is_none()
                && (entry.is_context_edit() || entry.is_compaction())
            {
                latest_invalidating_index = Some(index);
            }
        }
        let usage_index_i64 = usage_entry_index.map_or(-1, |index| index as i64);
        let latest_i64 = latest_invalidating_index.map_or(-1, |index| index as i64);
        let usage_in_tail = usage_index >= projected_message_count;
        // A synthetic (id-less) basis has no branch identity to compare: when
        // the caller supplied no path metadata (ephemeral/no-session run)
        // there is no compaction/context edit that could invalidate it.
        let synthetic_basis = usage_entry_id.is_none() && branch_entries.is_empty();
        if !(usage_in_tail || usage_index_i64 > latest_i64 || synthetic_basis) {
            // Stale: the estimate falls back to content, like the borrowed
            // estimator's tail of the same name.
            has_usage = false;
        }
    }
    if !has_usage {
        // The stale (or no-usage) fallback: the newest system message's JOINED
        // text plus PER-MESSAGE rounded weights of every non-system message.
        // System messages are otherwise skipped, so their sections and
        // `toolsAdded` are NOT charged here — the content floor below carries
        // them (the public estimator's rule).
        let system_units = stale_system_message.map_or(0, system_text_join_units);
        estimated = ceil_units(system_units).saturating_add(stale_ceil_units);
    }

    // The leading prompt's weights, weighed at most once for BOTH estimators
    // and only when a branch consumes them: the common session case (a trusted
    // usage record plus a system replay declaring the live tools) needs
    // neither the prompt-text scan nor the `tools[]` serialization.
    let described =
        system_prompt.is_some_and(|prompt| system_describes_prompt(floor_system_message, prompt));
    let prefix_needed = !has_usage;
    let prompt_text_needed = system_prompt.is_some() && (prefix_needed || !described);
    let declared_tools = match floor_system_message {
        Some(Message::System(system)) => system
            .tools_added
            .as_deref()
            .filter(|declared| !declared.is_empty()),
        _ => None,
    };
    let tool_list_needed =
        tools.is_some_and(|tools| !tools.is_empty()) && (prefix_needed || declared_tools.is_none());
    let prompt_text_units = if prompt_text_needed {
        Some(system_prompt.map_or(0, text_token_units))
    } else {
        None
    };
    let tool_list_units = if tool_list_needed {
        Some(tool_declaration_units(tools))
    } else {
        None
    };
    if !has_usage {
        // The leading prompt rides exactly when no usage record covers it
        // (`last_usage_index.is_none()` in the public estimator).
        let prefix = ceil_units(
            prompt_text_units
                .unwrap_or_else(|| system_prompt.map_or(0, text_token_units))
                .saturating_add(tool_list_units.unwrap_or_else(|| tool_declaration_units(tools))),
        );
        estimated = estimated.saturating_add(prefix);
    }

    // The content floor: the newest PROJECTED system message in full plus
    // every non-system projected message plus the single-count leading prompt
    // (tool declarations counted once, PIR-BIN-070).
    let floor = ceil_units(
        floor_units
            .saturating_add(floor_system_units)
            .saturating_add(request_floor_prompt_units_precomputed(
                floor_system_message,
                system_prompt,
                tools,
                prompt_text_units,
                tool_list_units,
            )),
    );
    (estimated, floor)
}

/// [`estimate_request_projected_context_tokens_pair`] under upstream pi's
/// COMPACTION weight: every message is `ceil(chars / 4)` with CJK counted like
/// ASCII (`compaction/compaction.ts::estimateTokens`), rounded per message
/// exactly like upstream's `estimateContextTokens`. The stale/system fallback
/// charges the newest system message in full (upstream
/// `estimateProjectedContextTokens`), and the content floor stays in the same
/// weight so the two numbers the trigger takes the max of cannot disagree.
///
/// This is the estimator `should_compact_request_refs` and the paged trigger
/// use; the Unicode-aware pair above stays for callers/tests that pin the
/// request-path weighting.
#[doc(hidden)]
pub fn estimate_request_projected_context_tokens_pair_pi<E: ProjectedEntry, P: PathEntry>(
    projected: &[E],
    tail: &[Message],
    branch_entries: &[P],
    system_prompt: Option<&str>,
    tools: Option<&[Tool]>,
) -> (u64, u64) {
    let projected_message_count: usize = projected.iter().map(|entry| entry.messages().len()).sum();
    let mut floor_tokens = 0u64;
    let mut floor_system_tokens = 0u64;
    let mut content_tokens = 0u64;
    let mut system_tokens: Option<u64> = None;
    let mut trailing_tokens = 0u64;
    let mut floor_system_message: Option<&Message> = None;
    let mut usage_info: Option<(usize, &Usage)> = None;
    let mut latest_prefix_timestamp = 0u64;
    for (index, message) in projected
        .iter()
        .flat_map(|entry| entry.messages().iter())
        .chain(tail.iter())
        .enumerate()
    {
        let tokens = pir_ai_types::estimate_message_tokens_pi(message);
        if matches!(message, Message::System(_)) {
            system_tokens = Some(tokens);
            if index < projected_message_count {
                floor_system_message = Some(message);
                floor_system_tokens = tokens;
            }
        } else {
            if index < projected_message_count {
                floor_tokens = floor_tokens.saturating_add(tokens);
            }
            content_tokens = content_tokens.saturating_add(tokens);
        }
        let timestamp = message_timestamp(message);
        if let Some(usage) =
            assistant_usage(message).filter(|_| timestamp >= latest_prefix_timestamp)
        {
            usage_info = Some((index, usage));
            trailing_tokens = 0;
        } else if usage_info.is_some() {
            trailing_tokens = trailing_tokens.saturating_add(tokens);
        }
        if !matches!(message, Message::System(_)) {
            latest_prefix_timestamp = latest_prefix_timestamp.max(timestamp);
        }
    }

    let mut has_usage = false;
    let mut estimated = 0u64;
    if let Some((usage_index, usage)) = usage_info {
        estimated = calculate_context_tokens(usage).saturating_add(trailing_tokens);
        has_usage = true;
        let mut message_index = 0usize;
        let mut usage_entry_id: Option<&str> = None;
        for entry in projected {
            let next = message_index + entry.messages().len();
            if usage_index < next {
                usage_entry_id = entry.id();
                break;
            }
            message_index = next;
        }
        let usage_entry_index = usage_entry_id.and_then(|id| {
            branch_entries
                .iter()
                .position(|entry| entry.id() == Some(id))
        });
        let latest_invalidating_index = branch_entries
            .iter()
            .rposition(|entry| entry.is_context_edit() || entry.is_compaction());
        let usage_index_i64 = usage_entry_index.map_or(-1, |index| index as i64);
        let latest_i64 = latest_invalidating_index.map_or(-1, |index| index as i64);
        let usage_in_tail = usage_index >= projected_message_count;
        let synthetic_basis = usage_entry_id.is_none() && branch_entries.is_empty();
        if !(usage_in_tail || usage_index_i64 > latest_i64 || synthetic_basis) {
            has_usage = false;
        }
    }
    if !has_usage {
        // Upstream's stale/no-usage path: the newest system message in full
        // plus every non-system message, per-message rounded.
        estimated = system_tokens
            .unwrap_or(0)
            .saturating_add(content_tokens)
            .saturating_add(pir_ai_types::estimate_prompt_tokens_pi(
                system_prompt,
                tools,
            ));
    }

    let floor = floor_tokens
        .saturating_add(floor_system_tokens)
        .saturating_add(pir_ai_types::request_floor_prompt_units_pi(
            floor_system_message,
            system_prompt,
            tools,
        ));
    (estimated, floor)
}

// ============================================================================
// Deferred projection materialization (threshold-hook building block)
// ============================================================================

thread_local! {
    /// Per-thread count of projection materializations (see
    /// [`projection_materializations`]). Thread-local so tests running in
    /// parallel in one process cannot observe each other's counts.
    static PROJECTION_MATERIALIZATIONS: std::cell::Cell<u64> = const {
        std::cell::Cell::new(0)
    };
}

/// The DEFERRED heavy step of the session threshold hook: materialize the
/// projection basis that cut-point selection and preparation need — the
/// snapshot entries deep-cloned plus the not-yet-projected context tail as
/// synthetic message entries ([`CutEntry::from_message`]).
///
/// The threshold check itself runs on the borrowed basis
/// ([`estimate_projected_context_tokens_with_tail`], plus
/// [`should_compact_tokens`]); only a positive decision pays for this copy.
/// Before the deferral the hook built this vector on EVERY provider request,
/// cloning the whole session projection and branch just to test the
/// threshold.
pub fn materialize_projected_tail(entries: &[CutEntry], tail: &[Message]) -> Vec<CutEntry> {
    PROJECTION_MATERIALIZATIONS.with(|counter| counter.set(counter.get().saturating_add(1)));
    let mut materialized = entries.to_vec();
    materialized.extend(tail.iter().cloned().map(CutEntry::from_message));
    materialized
}

/// Test/profiling probe (`#[doc(hidden)]`): how many projection
/// materializations ([`materialize_projected_tail`]) this thread performed.
/// Pins the deferral: a sub-threshold provider request must not materialize
/// anything, a threshold-triggering one materializes once.
#[doc(hidden)]
pub fn projection_materializations() -> u64 {
    PROJECTION_MATERIALIZATIONS.with(std::cell::Cell::get)
}

/// Reset this thread's [`projection_materializations`] counter (the probe's
/// starting point).
#[doc(hidden)]
pub fn reset_projection_materializations() {
    PROJECTION_MATERIALIZATIONS.with(|counter| counter.set(0));
}
