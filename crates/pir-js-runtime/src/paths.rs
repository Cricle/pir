//! The agent-directory resolution every module shares.
//!
//! The implementation lives in `pir-ai-types::paths` — the session layout and
//! the path helpers are needed by crates that must not depend on this runtime,
//! and the precedence rules must have exactly one home. This module remains as
//! the runtime's own entry point so an embedder of the JS runtime alone can
//! resolve its npm root / bytecode-cache location without learning the
//! session crate's shape.
//!
//! `pir-core` keeps its own [`agent_dir`](crate::paths::agent_dir) wrapper that
//! delegates here, so the precedence and the empty-value rule live in exactly
//! one place.

use std::path::{Path, PathBuf};

/// Agent dir: the first non-empty of the three spellings, else `~/.pi/agent`.
pub fn agent_dir() -> PathBuf {
    pir_ai_types::paths::agent_dir()
}

/// The resolution [`agent_dir`] performs, against explicitly supplied variable
/// values: the three agent-dir spellings in precedence order plus the home
/// directory used for the `~/.pi/agent` fallback.
///
/// The one implementation the process form and a caller passing its own values
/// share, so the precedence (and the empty-value rule) cannot drift — a harness
/// proving the ordering needs no process environment writes.
pub fn resolve_agent_dir_at(
    candidates: [Option<std::ffi::OsString>; 3],
    home: Option<std::ffi::OsString>,
) -> PathBuf {
    pir_ai_types::paths::resolve_agent_dir_at(candidates, home)
}

/// The home directory (`USERPROFILE` on Windows, `HOME` elsewhere).
pub fn home_dir() -> Option<PathBuf> {
    pir_ai_types::paths::home_dir()
}

/// The effective sandbox roots: the loader allow-list, the pi config root
/// (`~/.pi`, extension data dirs live at `~/.pi/<ext>`), the agent directory,
/// the OS temp scratch area and every live working directory, each in
/// check-normal form ([`crate::pir_node::bridge::normalize_for_check`]).
///
/// One computation, every consumer: the fs/sqlite write fence
/// ([`crate::pir_node::NodeRuntime::effective_roots`]), `child_process`'s
/// spawn-cwd fence and the fence a host hands to its own host functions all
/// call this, so the documented root set and the enforced set cannot drift.
/// The allow-list is edited at runtime by the loader, so callers pass their
/// current snapshot; duplicates collapse after normalization.
pub fn sandbox_roots(
    allowed_roots: &[PathBuf],
    cwds: impl IntoIterator<Item = PathBuf>,
) -> Vec<PathBuf> {
    let agent_dir = agent_dir();
    let mut roots: Vec<PathBuf> = Vec::with_capacity(allowed_roots.len() + 5);
    roots.extend(allowed_roots.iter().cloned());
    // Allowing `~/.pi/agent` (with credentials) while rejecting sibling
    // extension data dirs (`~/.pi/<ext>`, e.g. context-mode's sessions) was
    // not coherent; the whole pi config root is the extension data boundary.
    if let Some(pi_root) = agent_dir.parent() {
        roots.push(pi_root.to_path_buf());
    }
    roots.push(agent_dir);
    // Extensions use os.tmpdir() as scratch space (pi-subagents'
    // `pi-subagents-<scope>` temp roots are created during load).
    roots.push(std::env::temp_dir());
    roots.extend(cwds);
    let mut normalized: Vec<PathBuf> = Vec::with_capacity(roots.len());
    for root in roots {
        let root = crate::pir_node::bridge::normalize_for_check(&root);
        if !normalized.contains(&root) {
            normalized.push(root);
        }
    }
    normalized
}

/// Resolve a path to an absolute, lexically normalized string against the
/// ambient process state (see `pir_ai_types::paths::resolve_path_str`).
pub fn resolve_path_str(path: &str) -> String {
    pir_ai_types::paths::resolve_path_str(path)
}

/// [`resolve_path_str`] against explicitly supplied `home` and `cwd`.
pub fn resolve_path_str_with(path: &str, home: Option<&Path>, cwd: &Path) -> String {
    pir_ai_types::paths::resolve_path_str_with(path, home, cwd)
}
