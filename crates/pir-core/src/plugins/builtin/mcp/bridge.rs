use super::*;

/// Maximum bytes of a server-controlled MCP tool description kept in a
/// bridge. `tools/list` descriptions are arbitrary server text (bounded only
/// by the transport frame cap); a 64 KiB model-facing budget keeps one server
/// from pinning megabytes per tool across registry rebuilds.
pub const MAX_MCP_TOOL_DESCRIPTION_BYTES: usize = 64 * 1024;

/// Truncate an oversized server description at the budget on a UTF-8
/// boundary and report it, so the server log names the offender instead of
/// silently losing text.
pub(crate) fn bounded_tool_description(
    mut description: String,
    server: &str,
    tool: &str,
) -> String {
    let original_bytes = description.len();
    if original_bytes <= MAX_MCP_TOOL_DESCRIPTION_BYTES {
        return description;
    }
    let mut end = MAX_MCP_TOOL_DESCRIPTION_BYTES;
    while end > 0 && !description.is_char_boundary(end) {
        end -= 1;
    }
    description.truncate(end);
    tracing::warn!(
        server = %server,
        tool = %tool,
        original_bytes,
        kept_bytes = end,
        cap = MAX_MCP_TOOL_DESCRIPTION_BYTES,
        "MCP tool description truncated before registration"
    );
    description
}

/// Live metadata text held by [`McpToolBridge`] instances:
/// `(bridge_count, name_and_description_bytes)`.
///
/// C2-01 regression instrumentation. The old global `Box::leak` intern pool
/// never released tool text; bridges now own `Arc<str>` text and account for
/// it here, so a registry rebuild (register a new generation, drop the old)
/// returns to the same baseline instead of growing for the process lifetime.
pub(crate) fn live_mcp_bridge_text_stats() -> (usize, usize) {
    (
        LIVE_MCP_TOOL_TEXT_ENTRIES.load(Ordering::Relaxed),
        LIVE_MCP_TOOL_TEXT_BYTES.load(Ordering::Relaxed),
    )
}

pub(crate) static LIVE_MCP_TOOL_TEXT_ENTRIES: AtomicUsize = AtomicUsize::new(0);
pub(crate) static LIVE_MCP_TOOL_TEXT_BYTES: AtomicUsize = AtomicUsize::new(0);

impl Drop for McpToolBridge {
    fn drop(&mut self) {
        LIVE_MCP_TOOL_TEXT_ENTRIES.fetch_sub(1, Ordering::Relaxed);
        LIVE_MCP_TOOL_TEXT_BYTES.fetch_sub(self.text_bytes, Ordering::Relaxed);
    }
}

/// Agent-level exposure of an MCP exposure (upstream `toToolExposure`):
/// `codemode` and `deferred` both leave tools out of the codemode
/// description — they are not declared to the model — and differ only in
/// which activation surface reaches them.
pub(crate) fn tool_exposure(exposure: crate::config::mcp::McpExposure) -> ToolExposure {
    use crate::config::mcp::McpExposure;
    match exposure {
        McpExposure::Codemode | McpExposure::Deferred => ToolExposure::Deferred,
        McpExposure::Direct => ToolExposure::Direct,
        McpExposure::Hidden => ToolExposure::Hidden,
    }
}

impl McpToolBridge {
    /// Server-controlled descriptions are capped to this many bytes before a
    /// bridge holds them (also exposed here for the C2-01 regression test).
    #[doc(hidden)]
    pub const MAX_DESCRIPTION_BYTES: usize = MAX_MCP_TOOL_DESCRIPTION_BYTES;

    /// Live bridge text: `(bridge_count, name_and_description_bytes)`.
    ///
    /// C2-01 regression instrumentation: a registry rebuild must return this
    /// to its previous baseline instead of retaining old descriptions.
    #[doc(hidden)]
    pub fn live_text_stats() -> (usize, usize) {
        live_mcp_bridge_text_stats()
    }

    /// Build the bridge for one discovered tool with its pre-assigned
    /// registry name, using the exposure the manager resolved (upstream's
    /// `codemode` default).
    pub fn new(manager: Arc<McpManager>, discovered: DiscoveredTool, registered: String) -> Self {
        let exposure = discovered.exposure;
        Self::with_effective_exposure(manager, discovered, registered, exposure)
    }

    /// [`Self::new`] with the tool's effective exposure resolved against the
    /// file-level `builtinTools` default (the plugin's registration path):
    /// the manager's resolved exposure keeps upstream's `codemode` default,
    /// while `builtinTools: true` (pir's default) makes an unset `exposure`
    /// resolve to `direct`.
    pub fn with_effective_exposure(
        manager: Arc<McpManager>,
        discovered: DiscoveredTool,
        registered: String,
        exposure: McpExposure,
    ) -> Self {
        let server = discovered.server.clone();
        let tool = discovered.tool.name.clone();
        let description = discovered
            .tool
            .description
            .clone()
            .filter(|text| !text.trim().is_empty())
            .unwrap_or_else(|| {
                discovered
                    .tool
                    .title
                    .clone()
                    .filter(|text| !text.trim().is_empty())
                    .unwrap_or_else(|| format!("MCP tool {tool} from server {server}"))
            });
        let description = bounded_tool_description(description, &server, &tool);
        let namespace_description = manager
            .registry()
            .get(&server)
            .and_then(|entry| entry.config.base().description.clone());
        let mut namespace = mcp_server_namespace(&server);
        // `describeNamespace("docs")` finds `mcp__docs` (upstream
        // `registerTools`'s `aliases: [server]`).
        namespace.description = namespace_description;
        let name: Arc<str> = Arc::from(registered);
        let description: Arc<str> = Arc::from(description);
        let text_bytes = name.len() + description.len();
        LIVE_MCP_TOOL_TEXT_ENTRIES.fetch_add(1, Ordering::Relaxed);
        LIVE_MCP_TOOL_TEXT_BYTES.fetch_add(text_bytes, Ordering::Relaxed);
        Self {
            manager,
            server,
            tool,
            name,
            description,
            text_bytes,
            parameters: Some(normalize_parameters(discovered.tool.input_schema.clone())),
            output_schema: discovered.tool.output_schema.clone(),
            exposure: tool_exposure(exposure),
            namespace,
        }
    }
}

/// Tool input schemas must be objects; servers may omit `type` and providers
/// reject object schemas without `properties` (upstream `toParameters`).
pub(crate) fn normalize_parameters(schema: JsonValue) -> JsonValue {
    let mut schema = match schema {
        JsonValue::Object(map) => JsonValue::Object(map),
        _ => serde_json::json!({}),
    };
    if schema.get("type").is_none() {
        schema["type"] = JsonValue::String("object".to_owned());
    }
    if schema.get("properties").is_none() {
        schema["properties"] = serde_json::json!({});
    }
    schema
}

impl AgentTool for McpToolBridge {
    fn name(&self) -> &str {
        &self.name
    }

    fn description(&self) -> &str {
        &self.description
    }

    fn parameters(&self) -> Option<JsonValue> {
        self.parameters.clone()
    }

    fn output_schema(&self) -> Option<JsonValue> {
        // DRIFT D25 (upstream `24382bedd`): MCP tools declare the
        // `CallToolResult` codemode scripts receive (upstream
        // `createMcpResultSchema`) instead of leaning on a codemode-side MCP
        // detection (`MCP_TYPESCRIPT_PREAMBLE`/`mcpStructuredContentSchema`,
        // both removed upstream). The server tool's own `outputSchema` rides
        // `structuredContent` with its local `$ref`s relocated below it, so
        // they still resolve. Without a server schema, `structuredContent` is
        // the EMPTY schema — not `{ "type": "object" }` — because structured
        // content may be any JSON value (upstream `67996ab75`, the DRIFT D6
        // leftover); the declaration renderer turns `{}` into `unknown`.
        Some(crate::plugins::codemode::mcp_result_schema(
            self.output_schema.as_ref(),
        ))
    }

    fn execution_mode(&self) -> ToolExecutionMode {
        // MCP tools execute sequentially by default (upstream default
        // execution mode for exposed MCP tools).
        ToolExecutionMode::Sequential
    }

    fn exposure(&self) -> ToolExposure {
        self.exposure
    }

    fn namespace(&self) -> Option<ToolNamespace> {
        Some(self.namespace.clone())
    }

    fn has_external_side_effects(&self) -> bool {
        true
    }

    fn run(&self, args: &JsonValue, ctx: &ToolContext) -> BoxFuture<'static, ToolResult> {
        let manager = self.manager.clone();
        let server = self.server.clone();
        let tool = self.tool.clone();
        let arguments = args.clone();
        let aborted = ctx.is_aborted();
        // Live signal clone: the manager re-checks it before every dispatch,
        // so a call abandoned while an OAuth refresh is in flight is not sent
        // to the server (#10598; the pre-check above is only a snapshot).
        let signal = ctx.signal.clone();
        Box::pin(async move {
            if aborted {
                return ToolResult::error(
                    "Request was aborted before this tool call could execute",
                );
            }
            match manager
                .call_tool(&server, &tool, &arguments, signal.as_ref())
                .await
            {
                Ok(result) => convert_mcp_result(&server, &tool, result),
                Err(crate::mcp::error::McpError::Aborted) => {
                    ToolResult::error("Request was aborted before this tool call could execute")
                }
                Err(error) => ToolResult::error(error.to_string()),
            }
        })
    }
}
