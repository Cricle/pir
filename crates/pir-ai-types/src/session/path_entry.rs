//! The leaf-path entry facts the compaction-trigger estimate reads.
//!
//! Upstream reads the raw branch entries to decide whether a captured usage
//! record is stale (a later compaction or context edit invalidates it). These
//! three items are the borrowed/owned views of one entry's id and kind, so the
//! session paths never clone the branch.
//!
//! They live here, beside the on-disk record set, because `SessionManager`'s
//! own `branch_path_meta` / `branch_path_shared` return them: the session data
//! plane needs these types even in a build where the compaction *algorithms*
//! are compiled out. Only the estimator that consumes them is behind the
//! feature.

use std::sync::Arc;

use super::types::FileEntry;

/// One leaf-path entry as the projected estimate sees it: an id and the two
/// entry kinds that invalidate a stale usage record.
///
/// Implemented by [`FileEntry`] and by the borrowed metadata twin
/// [`PathEntryMeta`], so the session paths never clone the branch.
pub trait PathEntry {
    fn id(&self) -> Option<&str>;
    fn is_compaction(&self) -> bool;
    fn is_context_edit(&self) -> bool;
}

impl PathEntry for FileEntry {
    fn id(&self) -> Option<&str> {
        FileEntry::id(self)
    }
    fn is_compaction(&self) -> bool {
        matches!(self, FileEntry::Compaction(_))
    }
    fn is_context_edit(&self) -> bool {
        matches!(self, FileEntry::ContextEdit(_))
    }
}

/// Borrowed metadata of one leaf-path entry (see [`PathEntry`]).
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct PathEntryMeta {
    pub id: Option<String>,
    pub is_compaction: bool,
    pub is_context_edit: bool,
}

impl PathEntry for PathEntryMeta {
    fn id(&self) -> Option<&str> {
        self.id.as_deref()
    }
    fn is_compaction(&self) -> bool {
        self.is_compaction
    }
    fn is_context_edit(&self) -> bool {
        self.is_context_edit
    }
}

/// Owned [`PathEntry`] over a SHARED session entry handle ([`FileEntry`]): the
/// branch-snapshot shape the prompt-run compaction gate and its per-run
/// threshold hook hold across turns.
///
/// The hook reads `id()` equality plus the two entry-kind flags only.
/// [`PathEntryMeta`] owns one id `String` per path entry, so every prompt paid
/// an allocation + copy for every entry on the leaf path
/// (`SessionManager::branch_path_meta`); this shape keeps the manager's
/// `Arc<FileEntry>` instead (a refcount bump, no allocation, no id copy — the
/// entries are already shared with the projection metadata) and derives the
/// SAME id/flags from it.
#[derive(Debug, Clone)]
pub struct PathEntryShared(pub Arc<FileEntry>);

impl PathEntryShared {
    /// Borrow the shared session entry.
    pub fn entry(&self) -> &FileEntry {
        &self.0
    }
    /// Same fact as [`PathEntry::is_compaction`], for callers holding the
    /// concrete type (`branch.last().is_some_and(...)`).
    pub fn is_compaction(&self) -> bool {
        matches!(&*self.0, FileEntry::Compaction(_))
    }
    /// Same fact as [`PathEntry::is_context_edit`], for callers holding the
    /// concrete type.
    pub fn is_context_edit(&self) -> bool {
        matches!(&*self.0, FileEntry::ContextEdit(_))
    }
}

impl PathEntry for PathEntryShared {
    fn id(&self) -> Option<&str> {
        self.0.id()
    }
    fn is_compaction(&self) -> bool {
        PathEntryShared::is_compaction(self)
    }
    fn is_context_edit(&self) -> bool {
        PathEntryShared::is_context_edit(self)
    }
}
