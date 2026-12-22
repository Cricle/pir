use super::*;

/// One MCP server tool, exposed as a native [`AgentTool`].
pub struct McpToolBridge {
    pub(crate) manager: Arc<McpManager>,
    pub(crate) server: String,
    pub(crate) tool: String,
    /// Owned per live bridge (upstream `ExtensionTool`'s `Arc<str>` pattern):
    /// a registry rebuild drops the previous bridges, releasing their text.
    pub(crate) name: Arc<str>,
    pub(crate) description: Arc<str>,
    /// Bytes accounted in `LIVE_MCP_TOOL_TEXT_BYTES` (name + description).
    pub(crate) text_bytes: usize,
    pub(crate) parameters: Option<JsonValue>,
    pub(crate) output_schema: Option<JsonValue>,
    pub(crate) exposure: ToolExposure,
    pub(crate) namespace: ToolNamespace,
}
