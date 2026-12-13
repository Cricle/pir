
//! The projection metadata types both planes share.
//!
//! These live outside `compaction` because `SessionManager` builds them: its
//! `projection_entry_meta`, `branch_path_meta` and `branch_path_shared` return
//! them, and `SessionProjection` is the projection itself. A build with the
//! compaction ALGORITHMS compiled out still constructs and returns these —
//! only the estimator that consumes them is feature-gated.
//!
//! They are defined here (not in `pir-ai-types`) because they name
//! [`FileEntry`], which is part of this crate's session data plane.

use std::ops::Range;
use std::sync::Arc;

use pir_ai_types::{Message, session::types::FileEntry};

pub use pir_ai_types::session::{PathEntry, PathEntryMeta, PathEntryShared};

/// One projected entry: the raw append-only entry that owns this contribution
/// (shared with the session manager's entry list — a refcount bump, never a
/// clone of the stored messages) plus the range of model-visible messages it
/// contributes into the projection's aggregate list.
///
/// Empty for state-only entries, omissions, and non-newest compaction entries.
#[derive(Debug, Clone, PartialEq)]
pub struct ProjectedSessionEntry {
    pub source_entry: Arc<FileEntry>,
    pub messages: Range<usize>,
}

impl ProjectedSessionEntry {
    /// Number of model-visible messages this entry contributes.
    pub fn message_count(&self) -> usize {
        self.messages.len()
    }

    /// This entry's contribution, sliced out of the projection's aggregate
    /// message list. Saturating: a range beyond the aggregate yields an empty
    /// slice instead of panicking.
    pub fn messages_in<'a>(&self, projection_messages: &'a [Message]) -> &'a [Message] {
        let end = self.messages.end.min(projection_messages.len());
        let start = self.messages.start.min(end);
        &projection_messages[start..end]
    }
}

/// Per-entry metadata of a projection WITHOUT the messages: the shared source
/// entry plus the NUMBER of model-visible messages it contributes.
///
/// MEMORY SHAPE (pir extension): the compaction decision path (trigger check →
/// cut point → summarization) reads the live context's messages in entry
/// order, so it only needs to know how many messages each entry contributed
/// and what the entry is — never a second copy of the conversation. A
/// transcript-sized session therefore runs the whole compaction pipeline over
/// slices of the context it already holds.
#[derive(Debug, Clone, PartialEq)]
pub struct ProjectionEntryMeta {
    pub source_entry: Arc<FileEntry>,
    /// Number of model-visible messages this entry contributes (its
    /// [`ProjectedSessionEntry::message_count`]).
    pub message_count: usize,
}

impl ProjectionEntryMeta {
    /// Derive the metadata from a materialized projection (ranges — cheap).
    pub fn from_projection(entries: &[ProjectedSessionEntry]) -> Vec<ProjectionEntryMeta> {
        entries
            .iter()
            .map(|entry| ProjectionEntryMeta {
                source_entry: Arc::clone(&entry.source_entry),
                message_count: entry.message_count(),
            })
            .collect()
    }
}

/// The active, compaction-aware session view (upstream `SessionProjection`).
#[derive(Debug, Clone, PartialEq)]
pub struct SessionProjection {
    pub entries: Vec<ProjectedSessionEntry>,
    pub messages: Vec<Message>,
    pub thinking_level: String,
    pub model: Option<(String, String)>,
}

impl SessionProjection {
    /// The model-visible messages of one projected entry, borrowed from the
    /// aggregate list.
    pub fn entry_messages(&self, index: usize) -> &[Message] {
        match self.entries.get(index) {
            Some(entry) => entry.messages_in(&self.messages),
            None => &[],
        }
    }

    /// The per-entry message views paired with their source entries — the
    /// borrowed view the compaction basis walks (no message clone).
    pub fn message_slices(&self) -> impl Iterator<Item = (&FileEntry, Range<usize>)> {
        self.entries
            .iter()
            .map(|entry| (entry.source_entry.as_ref(), entry.messages.clone()))
    }
}
