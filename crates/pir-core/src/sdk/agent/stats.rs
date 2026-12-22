use super::*;

/// Fold ONE stored entry into a [`SessionStats`] accumulator for a paged
/// session's skipped prefix, so [`Agent::session_stats`] reports whole-session
/// totals without widening.
///
/// The per-message and per-usage accounting is the session's OWN fold
/// ([`crate::agent_session::add_stored_message_to_stats`] /
/// [`crate::agent_session::add_usage_to_stats`]); only the non-message usage
/// records (which have no stored message to fold) are handled here. A private
/// copy used to live in this file and had already drifted — it never
/// recomputed `tokens.total`.
pub(super) fn fold_entry_stats(stats: &mut SessionStats, entry: &FileEntry) {
    if entry.is_header() {
        return;
    }
    match entry {
        FileEntry::Message(message_entry) => {
            crate::agent_session::add_stored_message_to_stats(stats, &message_entry.message);
        }
        FileEntry::Usage(usage_entry) => {
            crate::agent_session::add_usage_to_stats(stats, &usage_entry.usage);
        }
        FileEntry::Compaction(compaction_entry) => {
            if let Some(usage) = &compaction_entry.usage {
                crate::agent_session::add_usage_to_stats(stats, usage);
            }
        }
        FileEntry::BranchSummary(summary_entry) => {
            if let Some(usage) = &summary_entry.usage {
                crate::agent_session::add_usage_to_stats(stats, usage);
            }
        }
        _ => {}
    }
}

/// Token contribution of one usage record, matching
/// [`crate::agent_session::SessionStats`]'s aggregation
/// (input + output + cache read + cache write).
///
/// Deliberately the component sum, not
/// [`pir_ai_types::util::calculate_context_tokens`]: the session's token
/// totals are component sums (see `agent_session::add_usage_to_stats`), while
/// the context estimator prefers a provider-reported `totalTokens`.
pub(super) fn usage_contribution(usage: &Usage) -> u64 {
    usage
        .input
        .saturating_add(usage.output)
        .saturating_add(usage.cache_read)
        .saturating_add(usage.cache_write)
}

/// Fold one stored entry into the running historical totals. Mirrors the
/// `session_stats` walk: assistant messages are turns (model round-trips) and
/// every assistant / tool-result / usage / summary record contributes tokens.
pub(super) fn accumulate_entry_totals(entry: &FileEntry, turns: &mut usize, tokens: &mut u64) {
    match entry {
        FileEntry::Message(message_entry) => match &message_entry.message {
            StoredMessage::Assistant(assistant) => {
                *turns = turns.saturating_add(1);
                *tokens = tokens.saturating_add(usage_contribution(&assistant.usage));
            }
            StoredMessage::ToolResult(result) => {
                if let Some(usage) = &result.usage {
                    *tokens = tokens.saturating_add(usage_contribution(usage));
                }
            }
            _ => {}
        },
        FileEntry::Usage(usage_entry) => {
            *tokens = tokens.saturating_add(usage_contribution(&usage_entry.usage));
        }
        FileEntry::Compaction(compaction_entry) => {
            if let Some(usage) = &compaction_entry.usage {
                *tokens = tokens.saturating_add(usage_contribution(usage));
            }
        }
        FileEntry::BranchSummary(summary_entry) => {
            if let Some(usage) = &summary_entry.usage {
                *tokens = tokens.saturating_add(usage_contribution(usage));
            }
        }
        _ => {}
    }
}

/// Session-recorded settings live in
/// [`crate::session_manager::recorded_settings`] so the headless hosts can
/// read them without the `sdk` feature; the type and reader are re-exported
/// here to keep the SDK-internal call sites and its single source of truth.
pub(crate) use crate::session_manager::recorded_settings::recorded_session_settings as session_recorded_settings;

/// Recompute a session's historical turn/token totals without materializing
/// its transcript: a paged session streams its skipped prefix one entry at a
/// time (bounded memory), then walks the resident window.
pub(crate) fn session_history_totals(manager: &SessionManager) -> UsageSnapshot {
    let mut turns = 0usize;
    let mut tokens = 0u64;
    let _ = manager
        .for_each_prefix_entry(|entry| accumulate_entry_totals(&entry, &mut turns, &mut tokens));
    for entry in manager.resident_entries() {
        accumulate_entry_totals(entry.as_ref(), &mut turns, &mut tokens);
    }
    UsageSnapshot {
        turns,
        total_tokens: tokens,
    }
}
