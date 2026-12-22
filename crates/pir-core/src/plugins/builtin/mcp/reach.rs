use super::*;

/// Whether a call that reaches `reach` (upstream `ToolDefinition.reachesTools`,
/// parsed into [`ToolReach`]) needs `server`: it reaches every tool, or one of
/// its words contains the server's namespace (upstream `reachesServer`,
/// index.ts:224-228 — `word.includes(namespace)`, so words may over-match).
pub fn reaches_server(reach: &ToolReach, server: &str) -> bool {
    reach.reaches_namespace(&crate::mcp::registry::mcp_namespace(server))
}
