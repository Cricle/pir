use super::*;

/// Locate the trailing failed attempt of a run: the last assistant message
/// followed only by tool results that answer one of its tool calls. Returns
/// that assistant's index plus the indices of its derived results, in order.
///
/// This is the message-side half of upstream `_omitRecoveryAttempt`
/// (agent-session.ts:1244-1271), which scans forward from the failed
/// assistant until the next assistant and pairs results by `toolCallId`.
/// Here the scan runs to the END of the list because the assistant must be the
/// LAST one: a length stop with tool calls appends its synthetic error
/// results after the assistant, so `messages.last()` alone missed exactly the
/// #11227 shape. Any other trailing message (a steering prompt injected after
/// the turn, a non-matching result) means the attempt is no longer the run
/// tail and `None` is returned.
///
/// Tool-call ids are compared as exact strings, including the empty id a
/// malformed model response may carry: an empty id matches only an empty id
/// (never a wildcard), and the ordinal-keyed persistence ledger decides which
/// entry each match targets, so duplicate/empty ids cannot misfire.
pub(super) fn trailing_attempt_ordinals(messages: &[Message]) -> Option<Vec<usize>> {
    let assistant_index = messages
        .iter()
        .rposition(|message| matches!(message, Message::Assistant(_)))?;
    let Message::Assistant(assistant) = &messages[assistant_index] else {
        return None;
    };
    let tool_call_ids: std::collections::BTreeSet<&str> = assistant
        .content
        .iter()
        .filter_map(|block| match block {
            ContentBlock::ToolCall(call) => Some(call.id.as_str()),
            _ => None,
        })
        .collect();
    let mut ordinals = vec![assistant_index];
    for (index, message) in messages.iter().enumerate().skip(assistant_index + 1) {
        match message {
            Message::ToolResult(result) if tool_call_ids.contains(result.tool_call_id.as_str()) => {
                ordinals.push(index);
            }
            _ => return None,
        }
    }
    Some(ordinals)
}

/// Persist the recovery omission (upstream `_omitRecoveryAttempt`): append a
/// `replacement: null` context edit for every target entry, so the failed
/// assistant and the tool results derived from its calls leave the
/// model-visible projection TOGETHER. The raw transcript keeps the message
/// entries (the durable pair); a resumed session replays the edits, so no
/// provider request ever sees an unpaired `toolResult` (#11227).
///
/// Every target must resolve to a persisted entry before the first edit is
/// written — but a partially persisted attempt is still an orphan: if the
/// failed assistant landed and its result did not (the post-run batch could
/// not write it), leaving the assistant visible is exactly the `tool_use`
/// without `tool_result` a provider rejects. So the edit set is the RESOLVED
/// subset: a target with no entry is skipped with a diagnostic, and every
/// target that IS in storage is omitted. The ledger is keyed by
/// produced-message ordinal, so duplicate and empty `toolCallId`s cannot make
/// two targets resolve to the same entry.
pub(super) async fn omit_recovery_attempt_entries(
    session: &Arc<tokio::sync::Mutex<SessionManager>>,
    ledger: &PersistLedger,
    ordinals: &[usize],
) {
    if ordinals.is_empty() {
        return;
    }
    let mut entry_ids = Vec::with_capacity(ordinals.len());
    let mut missing = 0usize;
    for ordinal in ordinals {
        match ledger.entry_id(*ordinal) {
            Some(entry_id) => entry_ids.push(entry_id),
            None => missing += 1,
        }
    }
    if missing > 0 {
        crate::ext_diag!(
            "[session] recovery omission covers {} of {} attempt messages: {missing} never reached storage",
            entry_ids.len(),
            ordinals.len()
        );
    }
    if entry_ids.is_empty() {
        return;
    }
    let expected_session_id = ledger.run_session_id();
    let mut session = session.lock().await;
    // The omission edits target entry ids of the run's OWN transcript. After
    // a swap those ids do not exist in the replacement; refuse before the
    // first edit instead of probing (and potentially matching an unrelated
    // id) in the new manager.
    if let Some(expected_session_id) = expected_session_id.as_deref() {
        if session.id() != expected_session_id {
            tracing::debug!(
                expected_session_id,
                "dropped the recovery omission after the session storage was swapped"
            );
            return;
        }
    }
    for entry_id in entry_ids {
        if let Err(error) = session.append_context_edit(&entry_id, None) {
            crate::ext_diag!("[session] failed to omit recovery entry {entry_id}: {error}");
            return;
        }
    }
}
