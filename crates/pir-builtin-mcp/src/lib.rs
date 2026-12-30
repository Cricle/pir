//! Independent, host-neutral core of the `mcp` builtin.
//!
//! The MCP runtime — server lifecycle, rmcp transports, OAuth, tool exposure
//! and the registry bridge — stays host-side because it owns process and
//! network state. This crate owns the pure naming rules the host and the relay
//! both need: the `<server>__<tool>` namespace and the `mcp__<server>__<tool>`
//! tool prefix.
//!
//! It has no dependencies at all — not `pir-core`, not `pir-plugin-api`.

#![deny(unsafe_code)]

/// Prefix of every model-facing MCP tool name.
pub const MCP_TOOL_PREFIX: &str = "mcp__";

/// Separator between server and tool, and inside a namespaced server id.
pub const MCP_NAME_SEPARATOR: &str = "__";

/// Namespace of one server's tools: `mcp__<server>` with every character
/// outside `[A-Za-z0-9_]` replaced by `_` (upstream `mcpNamespace`), i.e. the
/// SAME sanitizer [`plain_tool_name`] applies to the registered tool name.
///
/// One charset for both halves is what keeps a namespace a prefix of the
/// names it owns: a server such as `my.server name` registers
/// `mcp__my_server_name__x`, so a namespace that kept the `.`/space would
/// never match and the server would silently lose its tool attribution.
/// Case is preserved.
pub fn mcp_namespace(server: &str) -> String {
    format!("{MCP_TOOL_PREFIX}{}", sanitize(server))
}

/// The one name sanitizer: everything outside `[A-Za-z0-9_]` becomes `_`.
fn sanitize(text: &str) -> String {
    text.chars()
        .map(|character| {
            if character.is_ascii_alphanumeric() || character == '_' {
                character
            } else {
                '_'
            }
        })
        .collect()
}

/// The plain `mcp__<server>__<tool>` name: everything outside `[A-Za-z0-9_]`
/// becomes `_` (upstream `createMcpToolName`).
pub fn plain_tool_name(server: &str, tool: &str) -> String {
    sanitize(&format!(
        "{}{MCP_NAME_SEPARATOR}{tool}",
        mcp_namespace(server)
    ))
}

/// Whether `name` is an MCP tool name.
pub fn is_mcp_tool_name(name: &str) -> bool {
    name.starts_with(MCP_TOOL_PREFIX)
}
