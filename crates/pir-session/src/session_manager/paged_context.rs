//! Full model context for a LINEAR paged session, without widening it.
//!
//! A paged manager (`SessionManager::open_paged`) keeps only a byte-bounded
//! tail window resident; the skipped prefix lives on disk. Print mode, whose
//! compaction-disabled path must send the COMPLETE transcript, used to call
//! `widen_to_full` and then `build_session_projection`, which materializes the
//! transcript twice: once as the manager's `Vec<Arc<FileEntry>>` and once as
//! the projection's `Vec<Message>`.
//!
//! This module builds the projection directly from the file in ONE bounded
//! pass: each line is classified AND, when it is a plain message on the linear
//! chain, parsed and MOVED into the aggregate `Vec<Message>` as the scan walks
//! forward.
//!
//! The first shape used a structural pass over the whole file (prove the
//! header, the linear parent chain and the plain-message/state-only kinds)
//! followed by a second full pass to materialize the messages. Every print
//! resume of a linear paged session therefore read the whole file TWICE
//! (measured 2.000x of the file size on the read-byte probe), although the
//! caller only needs one copy of the transcript. Fusing validation and
//! materialization removes that second read: a line is materialized only after
//! its own chain link and kind are accepted, and any shape this builder does
//! not reproduce exactly still returns `None` so the caller widens.
//!
//! Peak memory is therefore the conversation itself (one copy) plus one
//! parsed line — never the entry list and the message aggregate at the same
//! time, and no per-line table. Semantics are identical to
//! `build_session_projection` on a linear chain: file order is path order and
//! every message entry contributes exactly its stored message (the `!!`
//! bash-execution exclusion matches `visit_entry_context_messages`).

use std::io::BufRead;

use serde::Deserialize;

use super::types::{FileEntry, StoredMessage};
use super::{SessionManager, SESSION_READ_BUFFER_SIZE};
use pir_ai_types::Message;

/// The model-visible transcript produced by
/// [`SessionManager::build_paged_prompt_context`].
#[derive(Debug)]
pub struct PagedPromptContext {
    pub messages: Vec<Message>,
}

impl SessionManager {
    /// Build the full model context of a linear paged session without
    /// materializing the skipped prefix as session entries.
    ///
    /// Returns `Ok(None)` when the manager is not paged, or when the session
    /// is not a plain linear chain (a branch, a compaction checkpoint, a
    /// branch summary, a custom message, a context edit, or an unparseable
    /// line). Callers that need the complete semantics in those cases must
    /// widen first; this method never guesses.
    ///
    /// The manager is NOT mutated: it stays paged, so appends keep working
    /// against its resident tail and a later compaction can still widen
    /// explicitly.
    ///
    /// The `session` feature OFF has no JSONL reader and therefore no paged
    /// sessions; the method returns `Ok(None)` and the caller widens (a no-op
    /// there).
    pub fn build_paged_prompt_context(&self) -> crate::Result<Option<PagedPromptContext>> {
        if !self.is_paged() {
            return Ok(None);
        }
        let Some(path) = self.session_file.as_deref() else {
            return Ok(None);
        };
        let file = std::fs::File::open(path)
            .map_err(|error| anyhow::anyhow!("cannot read session {}: {error}", path.display()))?;
        let mut reader = std::io::BufReader::with_capacity(SESSION_READ_BUFFER_SIZE, file);
        let mut bytes: Vec<u8> = Vec::new();
        let mut messages: Vec<Message> = Vec::new();
        let mut seen_header = false;
        let mut expected_parent: Option<String> = None;
        let mut last_id: Option<String> = None;
        loop {
            bytes.clear();
            let read = reader.read_until(b'\n', &mut bytes).map_err(|error| {
                anyhow::anyhow!("cannot read session {}: {error}", path.display())
            })?;
            if read == 0 {
                break;
            }
            if bytes.last() == Some(&b'\n') {
                bytes.pop();
            }
            let text = String::from_utf8_lossy(&bytes);
            if text.trim().is_empty() {
                continue;
            }
            // The light structural parse also rejects an unparseable line:
            // `load_entries_from_file` skips it, but the next entry's parent
            // chain still names its id, which a linear scan cannot
            // reconstruct — the caller widens instead.
            let Ok(meta) = serde_json::from_str::<LineMeta>(&text) else {
                return Ok(None);
            };
            let Some(kind) = meta.kind.as_deref() else {
                return Ok(None);
            };
            if !seen_header {
                if kind != "session" {
                    return Ok(None);
                }
                seen_header = true;
                continue;
            }
            let Some(id) = meta.id.as_deref().filter(|id| !id.is_empty()) else {
                return Ok(None);
            };
            // Every entry must parent the previous chain link: a branch, a
            // fork, or a skipped broken line breaks this and takes the
            // widening path.
            if meta.parent_id.as_deref() != expected_parent.as_deref() {
                return Ok(None);
            }
            expected_parent = Some(id.to_owned());
            last_id = Some(id.to_owned());
            match kind {
                "message" => {
                    // The line's chain link and kind are already accepted, so
                    // materializing now is exactly what the old second pass
                    // did after its full structural scan — without re-reading
                    // the file.
                    let Some(FileEntry::Message(entry)) =
                        super::parse_entry_line_with_version(&text, Some(3))
                    else {
                        // The light scan accepted a line the full parse does
                        // not deserialize (a shape this builder must not
                        // reproduce). Fall back to the exact widening path
                        // instead of assembling a partial transcript.
                        return Ok(None);
                    };
                    match entry.message {
                        // `!!` bash records stay in the transcript but not in
                        // the model context (upstream `convertToLlm`; the
                        // projection's `visit_entry_context_messages` applies
                        // the same rule).
                        StoredMessage::BashExecution(bash) if bash.excluded() => {}
                        message => messages.push(message.into()),
                    }
                }
                kind if is_state_entry(kind) => {}
                // compaction / branch_summary / custom_message / context_edit
                // / unknown: context semantics this builder does not
                // reproduce.
                _ => return Ok(None),
            }
        }
        if !seen_header {
            return Ok(None);
        }
        // The manager's leaf must be the final entry the walk read: a stale
        // leaf id (the file gained an entry after the paged open) would make
        // the projection diverge from the manager's own view.
        if self.leaf_id() != last_id.as_deref() {
            return Ok(None);
        }
        Ok(Some(PagedPromptContext { messages }))
    }
}

/// The fields the light structural check needs from one line. Unknown message
/// payloads are skipped by serde without allocating their text; accepted
/// message lines are then fully parsed once.
#[derive(Deserialize)]
struct LineMeta {
    #[serde(rename = "type", default)]
    kind: Option<String>,
    #[serde(default)]
    id: Option<String>,
    #[serde(rename = "parentId", default)]
    parent_id: Option<String>,
}

/// State-only entries that carry a chain link but contribute no context.
fn is_state_entry(kind: &str) -> bool {
    matches!(
        kind,
        "thinking_level_change" | "model_change" | "usage" | "label" | "session_info" | "custom"
    )
}

