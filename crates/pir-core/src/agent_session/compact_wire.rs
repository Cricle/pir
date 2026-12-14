//! Wire shapes shared by the compaction session event and the RPC response.
//!
//! Split out of `compact.rs` so the `impl AgentSession` module does not also
//! own JSON serialization. Every function here is pure over the leaf
//! `CompactionResult` plus the session store; no engine state is touched.

use std::sync::Arc;

use serde_json::Value as JsonValue;

use crate::session_manager::SessionManager;
use pir_ai_types::CompactionResult;

/// [`FileEntry::Compaction`] entry in its session-file wire shape (upstream
/// `CompactionEntry`: `type: "compaction"`, `id`, `parentId`, `timestamp`,
/// `summary`, `firstKeptEntryId`, `tokensBefore`, plus `details`/`usage`/
/// `systemMessage` when set).
///
/// Only a persisted entry can be reported: a store-less (ephemeral) session
/// has no entry, so the caller omits `compactionEntry` instead of fabricating
/// ids and timestamps.
pub async fn compaction_entry_wire(
    session: Option<&Arc<tokio::sync::Mutex<SessionManager>>>,
    entry_id: Option<&str>,
) -> Option<JsonValue> {
    let entry_id = entry_id?;
    let session = session?;
    let session = session.lock().await;
    let entry = session.entry(entry_id)?;
    serde_json::to_value(entry).ok()
}

/// The wire `CompactionResult` object (upstream `CompactionResult`,
/// agent-session.ts:2868-2875: summary / firstKeptEntryId / tokensBefore /
/// estimatedTokensAfter / usage / details).
///
/// Shared by the `compaction_end` session event and the RPC `compact`
/// response (upstream rpc-mode.ts returns the whole `CompactionResult`), so
/// the two surfaces can never drift: `usage` is the summarizer response's
/// usage (zeroes when the provider reported none) and `details` the
/// `CompactionDetails` file lists.
pub fn compaction_result_wire(result: &CompactionResult, estimated_tokens_after: u64) -> JsonValue {
    serde_json::json!({
        "summary": result.summary,
        "firstKeptEntryId": result.first_kept_entry_id,
        "tokensBefore": result.tokens_before,
        "estimatedTokensAfter": estimated_tokens_after,
        "usage": serde_json::to_value(result.usage).unwrap_or(JsonValue::Null),
        "details": compaction_details(result),
    })
}

/// Compaction entry `details` object: the file-operation lists upstream
/// persists alongside the summary (`CompactionDetails`).
pub fn compaction_details(result: &CompactionResult) -> JsonValue {
    serde_json::json!({
        "readFiles": result.read_files,
        "modifiedFiles": result.modified_files,
    })
}
