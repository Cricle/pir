use super::*;

// ---------------------------------------------------------------------------
// Incremental branch text (R7)
// ---------------------------------------------------------------------------

/// Render (or EXTEND) the snapshot's branch text from the live leaf path.
///
/// The rendered bytes are exactly the pre-R7 inline loop's: `[` + the borrowed
/// per-entry `serde_json` texts `,`-joined + `]` (root → leaf, the order
/// [`crate::session_manager::SessionManager::projected_branch_path`] returns).
/// The full-render arm below IS that loop, so the cache can never drift from
/// the direct render.
///
/// `cached` (the previous push's entry) is used only when it was rendered from
/// the same session storage AND its covered path ids are a prefix of the live
/// path — the exact precondition for splicing the cached text: an append
/// parents off the current leaf and advances it (`append_entry` sets
/// `leaf_id` for every entry type), so the path grows only at its END, and
/// immutable `Arc<FileEntry>` handles make equal ids at equal positions mean
/// equal serialized bytes. Every other shape change (`branch` / `reset_leaf`
/// to a non-descendant, a `branch_with_summary` re-parent, a trim/widen
/// window, a storage switch) fails the prefix check and full-renders.
#[doc(hidden)]
pub fn build_branch_text(
    session: &crate::session_manager::SessionManager,
    key: BranchTextCacheKey,
    cached: Option<CachedBranchText>,
) -> (Arc<str>, CachedBranchText) {
    // The walk is needed on both paths (it is the only source of the delta
    // entries), and with the manager's persistent `EntryPositions` it is
    // O(depth) — the serialization below, not the walk, is the cost R7
    // removes.
    let path = session.projected_branch_path(session.leaf_id());
    let cached = cached.filter(|cached| {
        cached.key.session_id == key.session_id
            && cached.key.session_path == key.session_path
            && cached.key.storage_generation == key.storage_generation
            && path.len() >= cached.path_ids.len()
            && path[..cached.path_ids.len()]
                .iter()
                .zip(&cached.path_ids)
                .all(|(entry, id)| entry.entry_id() == id)
    });
    if let Some(cached) = cached {
        BRANCH_TEXT_EXTENDS.with(|calls| calls.set(calls.get().saturating_add(1)));
        let covered = cached.path_ids.len();
        let appended = &path[covered..];
        // One splice: the cached text minus its closing `]`, then the appended
        // entries' serialized texts, then the bracket. Byte-identical to the
        // full render (the same per-entry texts, `,`-joined, no whitespace).
        let mut text = String::with_capacity(cached.text.len() + appended.len() * 256 + 2);
        if covered == 0 {
            // The cached path was empty: `[]` minus `]` is `[`, and the
            // first appended entry must not get a leading comma.
            text.push('[');
        } else {
            text.push_str(&cached.text[..cached.text.len() - 1]);
        }
        let mut first = covered == 0;
        for entry in appended {
            if !first {
                text.push(',');
            }
            first = false;
            text.push_str(&json_text_or_null(*entry));
        }
        text.push(']');
        let mut path_ids = cached.path_ids;
        path_ids.extend(appended.iter().map(|entry| entry.entry_id().to_owned()));
        let shared: Arc<str> = text.into();
        return (
            Arc::clone(&shared),
            CachedBranchText {
                key,
                text: shared,
                path_ids,
            },
        );
    }
    BRANCH_TEXT_FULL_BUILDS.with(|calls| calls.set(calls.get().saturating_add(1)));
    // The pre-R7 render, unchanged: borrowed per-entry serialization into ONE
    // string, no intermediate `Value` tree, no whole-path entry clone.
    let mut text = String::with_capacity(64 + path.len() * 256);
    text.push('[');
    let mut first = true;
    for entry in &path {
        if first {
            first = false;
        } else {
            text.push(',');
        }
        text.push_str(&json_text_or_null(*entry));
    }
    text.push(']');
    let path_ids = path
        .iter()
        .map(|entry| entry.entry_id().to_owned())
        .collect();
    let shared: Arc<str> = text.into();
    (
        Arc::clone(&shared),
        CachedBranchText {
            key,
            text: shared,
            path_ids,
        },
    )
}

/// R7 branch-text diagnostics: `(full renders, append-extends)` paid by
/// snapshot pushes on this thread since the last reset. A steady append-only
/// session must extend every push after the first; a branch/reset/trim/
/// storage switch must show exactly one full render.
#[doc(hidden)]
pub fn branch_text_cache_stats_for_test() -> (u64, u64) {
    (
        BRANCH_TEXT_FULL_BUILDS.with(|calls| calls.get()),
        BRANCH_TEXT_EXTENDS.with(|calls| calls.get()),
    )
}

/// Reset [`branch_text_cache_stats_for_test`].
#[doc(hidden)]
pub fn reset_branch_text_cache_stats_for_test() {
    BRANCH_TEXT_FULL_BUILDS.with(|calls| calls.set(0));
    BRANCH_TEXT_EXTENDS.with(|calls| calls.set(0));
}

/// R56 fragment-cache diagnostics: `(full builds, incremental extends)` paid
/// by snapshot pushes on this thread since the last reset. A steady
/// append-only session extends every push after the first; a structure
/// change (fork/branch/label/trim) must show exactly one full build.
#[doc(hidden)]
pub fn fragment_cache_stats_for_test() -> (u64, u64, u64) {
    (
        FRAGMENT_FULL_BUILDS.with(|calls| calls.get()),
        FRAGMENT_EXTENDS.with(|calls| calls.get()),
        FRAGMENT_EXTENDS_CLONED.with(|calls| calls.get()),
    )
}

/// Reset [`fragment_cache_stats_for_test`].
#[doc(hidden)]
pub fn reset_fragment_cache_stats_for_test() {
    FRAGMENT_FULL_BUILDS.with(|calls| calls.set(0));
    FRAGMENT_EXTENDS.with(|calls| calls.set(0));
    FRAGMENT_EXTENDS_CLONED.with(|calls| calls.set(0));
}
