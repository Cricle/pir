//! Stable, engine-free identity helpers shared by builtin implementation
//! crates and the pir host: the builtin name table, the `builtin:<name>` path
//! helpers and the narrow session-context snapshot. This crate intentionally
//! depends on no workspace crate.

#![deny(unsafe_code)]

use serde::{Deserialize, Serialize};
use serde_json::Value;

/// Stable bare names of every builtin known to this workspace.
///
/// These are the only literals the catalog rows, the protocol shells and the
/// engine factory table should use. Keeping them here lets a rename fail at
/// compile time instead of producing a plugin that answers to a slightly
/// different `builtin:<name>` path at runtime.
pub mod builtin_names {
    pub const SUBAGENT: &str = "subagent";
    pub const MODE: &str = "mode";
    pub const FOREMAN: &str = "foreman";
    pub const PLAN: &str = "plan";
    pub const MCP: &str = "mcp";
    pub const CODEMODE: &str = "codemode";
    pub const CONTEXT_MODE: &str = "context-mode";
    pub const TOOL_SEARCH: &str = "tool-search";
    pub const TOOL_REPAIR: &str = "tool-repair";
    pub const TODO: &str = "todo";
    pub const MEMORY: &str = "memory";
    pub const PHONE: &str = "phone";
}

/// Every user-selectable tool name owned by the `context-mode` builtin.
///
/// Lives here (rather than in the optional `pir-builtin-context-mode` crate)
/// so a trimmed host can still diagnose `--tools ctx_*` names as "compiled
/// without context-mode" instead of silently treating them as unknown.
pub const CTX_TOOL_NAMES: [&str; 11] = [
    "ctx_execute",
    "ctx_execute_file",
    "ctx_batch_execute",
    "ctx_batch",
    "ctx_index",
    "ctx_search",
    "ctx_resume",
    "ctx_fetch_and_index",
    "ctx_stats",
    "ctx_purge",
    "ctx_doctor",
];

/// Prefix that marks a plugin path as a compiled-in builtin (`builtin:<name>`).
pub const BUILTIN_PATH_PREFIX: &str = "builtin:";

/// The builtin name inside a `builtin:<name>` path, or `None` when `path` is
/// not a builtin path.
///
/// ```
/// use pir_plugin_api::builtin_name;
///
/// assert_eq!(builtin_name("builtin:todo"), Some("todo"));
/// assert_eq!(builtin_name("builtin:"), None);        // empty name
/// assert_eq!(builtin_name("npm:@scope/pkg"), None);  // not a builtin
/// ```
pub fn builtin_name(path: &str) -> Option<&str> {
    path.strip_prefix(BUILTIN_PATH_PREFIX)
        .filter(|name| !name.is_empty())
}

/// Whether `path` names a compiled-in builtin.
///
/// ```
/// use pir_plugin_api::is_builtin_path;
///
/// assert!(is_builtin_path("builtin:memory"));
/// assert!(!is_builtin_path("builtin:"));
/// ```
pub fn is_builtin_path(path: &str) -> bool {
    builtin_name(path).is_some()
}

/// The session facts a plugin may observe when the session context changes.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionContextSnapshot {
    /// The resolved model, as the host's JSON shape.
    pub model: Value,
    /// Current session id, absent for an ephemeral run.
    pub session_id: Option<String>,
    /// Working directory the session runs in, when known.
    pub cwd: Option<String>,
    /// Whether the project scope is trusted (see the host's trust store).
    pub project_trusted: bool,
}
