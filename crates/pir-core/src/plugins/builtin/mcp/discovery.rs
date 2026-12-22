#[allow(unused_imports)] // the facade scope carries the shared types
use super::*;

/// The `ensureDiscoveryActive` decision (upstream index.ts:498-537): which
/// discovery tools to activate, plus the flags its one-shot "unreachable"
/// warning reads. [`McpPlugin::discovery_activation`] produces it; the
/// session applies `activate` and warns when neither tool ends up reachable.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DiscoveryActivation {
    /// Tool names to append to the active set (never a replacement).
    pub activate: Vec<String>,
    /// Some enabled server exposes tools through `codemode`.
    pub needs_codemode: bool,
    /// Some enabled server exposes tools through `deferred`.
    pub needs_tool_search: bool,
    /// A registered `codemode` tool declares a reach (`reachesTools`).
    pub has_codemode: bool,
    /// A registered `tool_search` tool declares a reach.
    pub has_tool_search: bool,
    /// The `mcp.json` `autoEnableCodemode` flag (default true).
    pub auto_enable_codemode: bool,
}
