//! The one walker/ignore policy the file-content tools share (`grep` and
//! `find`).
//!
//! Both tools walk with ripgrep's `ignore` crate, and the policy below used to
//! be copy-pasted into each tool — it had already diverged (grep always
//! honored ignore files outside a checkout; `find` ran its own
//! `is_inside_git_repo` probe first). One helper now owns:
//!
//! * **Ignore semantics**: `.gitignore`, `.ignore`, `.git/info/exclude` and
//!   the global gitignore are honored — including outside a git checkout
//!   (`require_git(false)`, ripgrep's practical behavior; the crate default
//!   requires a `.git` directory). `respect_ignore == false` turns all of them
//!   off for GNU grep's search-everything mode (`pir grep --no-ignore`).
//! * **Hidden files**: searched (`hidden(false)`, i.e. `rg --hidden` / `fd
//!   --hidden`); the ignore rules above still prune the noisy ones.
//! * **VCS internals**: `.git` is pruned during traversal (not merely
//!   filtered from results, which would also drop every hit when the search
//!   root itself is inside `.git`). Depth 0 is exempt so explicitly searching
//!   a `.git` path still works.
//! * **Symlinks**: not followed. A symlink is a leaf entry (it can be
//!   reported), never descended, so a link cycle cannot hang the walk and a
//!   link cannot silently widen the search; this is the `ignore` default,
//!   pinned here so both tools keep it.
//!
//! Each tool keeps its own per-tool glob handling (`grep`'s include/exclude
//! overrides, `find`'s fd-style pattern match), which is not part of the
//! shared policy.

use std::ffi::OsStr;
use std::path::Path;

/// A [`ignore::WalkBuilder`] configured with the shared policy above.
///
/// `respect_ignore` is true for both tools' normal paths; only `pir grep
/// --no-ignore` (which drives [`super::grep_engine::search_sync`]) passes
/// false.
pub(super) fn walk_builder(root: &Path, respect_ignore: bool) -> ignore::WalkBuilder {
    let mut builder = ignore::WalkBuilder::new(root);
    // `rg --hidden`: search hidden files (the walker's default skips them);
    // the ignore rules below stay respected.
    builder.hidden(false);
    // Prune VCS internals during traversal. Depth 0 is exempt so explicitly
    // searching a `.git` directory (or a file inside it) still works.
    builder.filter_entry(|entry| entry.depth() == 0 || entry.file_name() != OsStr::new(".git"));
    // Honor .gitignore even outside a git repository (ripgrep's practical
    // behavior; the crate defaults to requiring a `.git` directory).
    builder.require_git(false);
    // Never descend a symlink (the crate default, pinned as policy).
    builder.follow_links(false);
    if !respect_ignore {
        // GNU grep semantics: every file is searched regardless of ignore
        // files.
        builder
            .ignore(false)
            .git_ignore(false)
            .git_global(false)
            .git_exclude(false)
            .parents(false);
    }
    builder
}
