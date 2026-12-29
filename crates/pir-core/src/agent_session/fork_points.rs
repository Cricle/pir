//! Fork points for `get_fork_messages` (upstream `getUserMessagesForForking`).
//!
//! Upstream (`agent-session.ts:4378-4397`) answers the user text messages of
//! the RAW session entries: `sessionManager.getEntries()` → `entry.type ===
//! "message"` → `entry.message.role === "user"` → keep when the joined text is
//! non-empty (`if (text)`).
//!
//! The projected (retained) context is NOT an equivalent source, for two
//! independent reasons:
//!
//! * after a compaction the projection starts at the cut point, so every user
//!   turn the summary replaced silently stopped being a fork point
//!   (PIR-BIN-139);
//! * the projection renders `custom` / `bashExecution` records (and the
//!   compaction summary itself) as `Message::User`, and those carry no stored
//!   message entry of their own — a fork selector built from them lists rows
//!   with an empty `entryId` that cannot be forked.
//!
//! The RPC handler
//! (`coding_agent::rpc::RpcServerState::handle_get_fork_messages`) and the
//! phone RPC passthrough (`AgentSession::phone_raw_command`) share this walk,
//! so the two can
//! never disagree about what counts as a fork point.

use std::sync::Arc;

use serde_json::{json, Value as JsonValue};

use crate::session_manager::{FileEntry, SessionManager, StoredMessage};
use pir_ai_types::{ContentBlock, UserRole};

/// The fork points among `entries` (oldest first), each `{ entryId, text }`.
///
/// Only a stored `message` entry whose STORED role is `user` qualifies:
/// `bashExecution` / `custom` records convert to `Message::User` for LLM
/// context (upstream `convertToLlm`), but upstream's walk checks the stored
/// role, so neither is a user turn to fork from. A stored user-shaped message
/// whose role is `system`/`developer` converts to `Message::System` /
/// `Message::Developer` and is skipped the same way.
pub(crate) fn fork_messages_from_entries(entries: &[Arc<FileEntry>]) -> Vec<JsonValue> {
    entries
        .iter()
        .filter_map(|entry| {
            let FileEntry::Message(message) = &**entry else {
                return None;
            };
            // Check the stored role before touching the payload; most entries
            // here are assistant/tool results. A `StoredMessage::User` whose
            // role is system/developer is NOT a user turn (it renders as a
            // system/developer message), so check the concrete role too.
            let StoredMessage::User(user) = &message.message else {
                return None;
            };
            if user.role != UserRole::User {
                return None;
            }
            // Upstream joins text blocks with an EMPTY separator
            // (`contentText(content, "")`); a pair of empty blocks is
            // empty text and must not become a fork point.
            let text: String = user
                .content
                .iter()
                .filter_map(|block| match block {
                    ContentBlock::Text(text) => Some(text.text.as_str()),
                    _ => None,
                })
                .collect();
            // Upstream keeps only entries with non-empty text (`if (text)`).
            (!text.is_empty()).then(|| json!({ "entryId": message.id, "text": text }))
        })
        .collect()
}

/// [`fork_messages_from_entries`] over the manager's raw entry list.
///
/// Callers that report the WHOLE session must widen a tail-first manager
/// first (`coding_agent::session_resolve::ensure_full_transcript`), exactly
/// like the other whole-session reads; this helper only walks what is
/// resident.
pub fn fork_messages(manager: &SessionManager) -> Vec<JsonValue> {
    fork_messages_from_entries(manager.resident_entries())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::session_manager::{FileEntry, MessageEntry};
    use pir_ai_types::{ContentBlock, TextContent, UserMessage, UserRole};

    fn message(id: &str, role: UserRole, blocks: Vec<ContentBlock>) -> Arc<FileEntry> {
        Arc::new(FileEntry::Message(MessageEntry {
            id: id.to_owned(),
            parent_id: None,
            timestamp: String::new(),
            message: StoredMessage::User(UserMessage {
                role,
                content: blocks,
                tools_added: None,
                tools_removed: None,
                sections: None,
                timestamp: 0,
            }),
        }))
    }

    fn text(value: &str) -> ContentBlock {
        ContentBlock::Text(TextContent {
            text: value.to_owned(),
            text_signature: None,
        })
    }

    #[test]
    fn fork_messages_join_without_separator_and_skip_empty_or_non_user_roles() {
        let entries = vec![
            message("a", UserRole::User, vec![text("he"), text("llo")]),
            message("empty", UserRole::User, vec![text(""), text("")]),
            message("system", UserRole::System, vec![text("sys")]),
            message("b", UserRole::User, vec![text("world")]),
        ];
        assert_eq!(
            fork_messages_from_entries(&entries),
            vec![
                json!({ "entryId": "a", "text": "hello" }),
                json!({ "entryId": "b", "text": "world" }),
            ]
        );
    }
}
