//! Independent, host-neutral core of the `mcp` builtin.
//!
//! The MCP runtime — server lifecycle, rmcp transports, OAuth, tool exposure
//! and the registry bridge — stays host-side because it owns process and
//! network state. This crate owns the pure naming rules the host and the relay
//! both need: the `<server>__<tool>` namespace and the `mcp__<server>__<tool>`
//! tool prefix.
//!
//! It depends on `pir-plugin-api` and third-party crates only — never on
//! `pir-core`.

#![deny(unsafe_code)]

/// Prefix of every model-facing MCP tool name.
pub const MCP_TOOL_PREFIX: &str = "mcp__";

/// Separator between server and tool, and inside a namespaced server id.
pub const MCP_NAME_SEPARATOR: &str = "__";

/// Namespace of one server's tools: `mcp__<server>` with `-` replaced by `_`
/// (upstream `mcpNamespace`). Case is preserved and every other character is
/// left alone — [`plain_tool_name`] is the one that sanitizes.
pub fn mcp_namespace(server: &str) -> String {
    format!("{MCP_TOOL_PREFIX}{}", server.replace('-', "_"))
}

/// The plain `mcp__<server>__<tool>` name: everything outside `[A-Za-z0-9_]`
/// becomes `_` (upstream `createMcpToolName`).
pub fn plain_tool_name(server: &str, tool: &str) -> String {
    format!("{}{MCP_NAME_SEPARATOR}{tool}", mcp_namespace(server))
        .chars()
        .map(|character| {
            if character.is_ascii_alphanumeric() || character == '_' {
                character
            } else {
                '_'
            }
        })
        .collect()
}

/// Whether `name` is an MCP tool name.
pub fn is_mcp_tool_name(name: &str) -> bool {
    name.starts_with(MCP_TOOL_PREFIX)
}

pir_plugin_api::builtin_plugin! {
    plugin = McpPlugin,
    name = pir_plugin_api::builtin_names::MCP,
    factory = new_mcp_plugin,
}
