use super::*;

impl McpResourceToolKind {
    pub(crate) fn name(self) -> &'static str {
        match self {
            Self::ListResources => crate::mcp::registry::LIST_MCP_RESOURCES_TOOL,
            Self::ListResourceTemplates => crate::mcp::registry::LIST_MCP_RESOURCE_TEMPLATES_TOOL,
            Self::ReadResource => crate::mcp::registry::READ_MCP_RESOURCE_TOOL,
        }
    }

    pub(crate) fn description(self) -> &'static str {
        match self {
            Self::ListResources => {
                "Lists resources provided by MCP servers. Resources allow servers to share data that provides context to language models, such as files, database schemas, or application-specific information. Prefer resources over web search when possible."
            }
            Self::ListResourceTemplates => {
                "Lists resource templates provided by MCP servers. Parameterized resource templates allow servers to share data that takes parameters and provides context to language models, such as files, database schemas, or application-specific information. Prefer resource templates over web search when possible."
            }
            Self::ReadResource => {
                "Read a specific resource from an MCP server given the server name and resource URI."
            }
        }
    }

    pub(crate) fn parameters(self) -> JsonValue {
        match self {
            Self::ReadResource => serde_json::json!({
                "type": "object",
                "properties": {
                    "server": {
                        "type": "string",
                        "description": "MCP server name exactly as configured. Must match the 'server' field returned by list_mcp_resources.",
                    },
                    "uri": {
                        "type": "string",
                        "description": "Resource URI to read. Must be one of the URIs returned by list_mcp_resources.",
                    },
                },
                "required": ["server", "uri"],
                "additionalProperties": false,
            }),
            _ => serde_json::json!({
                "type": "object",
                "properties": {
                    "server": {
                        "type": "string",
                        "description": "MCP server name. Omit to list every server with resources.",
                    },
                    "cursor": {
                        "type": "string",
                        "description": "Opaque cursor from a previous call with the same server; omit for the first page.",
                    },
                },
                "additionalProperties": false,
            }),
        }
    }

    pub(crate) fn output_schema(self) -> JsonValue {
        let optional_string = serde_json::json!({ "type": "string" });
        let listing_errors = serde_json::json!({
            "type": "array",
            "description": "Servers that could not be listed",
            "items": {
                "type": "object",
                "properties": {
                    "server": { "type": "string" },
                    "error": { "type": "string" },
                },
                "required": ["server", "error"],
            },
        });
        match self {
            Self::ListResources => serde_json::json!({
                "type": "object",
                "properties": {
                    "server": optional_string,
                    "resources": {
                        "type": "array",
                        "items": {
                            "type": "object",
                            "properties": {
                                "server": { "type": "string" },
                                "uri": { "type": "string" },
                                "name": { "type": "string" },
                                "title": optional_string,
                                "description": optional_string,
                                "mimeType": optional_string,
                                "size": { "type": "number" },
                            },
                            "required": ["server", "uri", "name"],
                        },
                    },
                    "nextCursor": optional_string,
                    "errors": listing_errors,
                },
                "required": ["resources"],
            }),
            Self::ListResourceTemplates => serde_json::json!({
                "type": "object",
                "properties": {
                    "server": optional_string,
                    "resourceTemplates": {
                        "type": "array",
                        "items": {
                            "type": "object",
                            "properties": {
                                "server": { "type": "string" },
                                "uriTemplate": {
                                    "type": "string",
                                    "description": "RFC 6570 URI template",
                                },
                                "name": { "type": "string" },
                                "title": optional_string,
                                "description": optional_string,
                                "mimeType": optional_string,
                            },
                            "required": ["server", "uriTemplate", "name"],
                        },
                    },
                    "nextCursor": optional_string,
                    "errors": listing_errors,
                },
                "required": ["resourceTemplates"],
            }),
            Self::ReadResource => serde_json::json!({
                "type": "object",
                "properties": {
                    "server": { "type": "string" },
                    "uri": { "type": "string" },
                    "contents": {
                        "type": "array",
                        "items": {
                            "anyOf": [
                                {
                                    "type": "object",
                                    "properties": {
                                        "uri": { "type": "string" },
                                        "mimeType": optional_string,
                                        "text": { "type": "string" },
                                    },
                                    "required": ["uri", "text"],
                                },
                                {
                                    "type": "object",
                                    "properties": {
                                        "uri": { "type": "string" },
                                        "mimeType": optional_string,
                                        "blob": {
                                            "type": "string",
                                            "description": "base64",
                                        },
                                    },
                                    "required": ["uri", "blob"],
                                },
                            ],
                        },
                    },
                },
                "required": ["server", "uri", "contents"],
            }),
        }
    }
}

/// One aggregate resource tool (upstream `createMcpResourceToolDefinitions`).
/// `exposure` is decided at registration from the servers that have resources;
/// the servers themselves are resolved per call from the live connections.
pub struct McpResourceTool {
    pub(crate) manager: Arc<McpManager>,
    pub(crate) kind: McpResourceToolKind,
    pub(crate) exposure: ToolExposure,
}

impl McpResourceTool {
    pub fn new(
        manager: Arc<McpManager>,
        kind: McpResourceToolKind,
        exposure: ToolExposure,
    ) -> Self {
        Self {
            manager,
            kind,
            exposure,
        }
    }
}

impl AgentTool for McpResourceTool {
    fn name(&self) -> &'static str {
        self.kind.name()
    }

    fn description(&self) -> &'static str {
        self.kind.description()
    }

    fn parameters(&self) -> Option<JsonValue> {
        Some(self.kind.parameters())
    }

    fn output_schema(&self) -> Option<JsonValue> {
        Some(self.kind.output_schema())
    }

    fn exposure(&self) -> ToolExposure {
        self.exposure
    }

    fn annotations(&self) -> Option<crate::agent::tool_execution::ToolAnnotations> {
        // Upstream `annotations: { readOnlyHint: true }` for all three.
        Some(crate::agent::tool_execution::ToolAnnotations {
            read_only_hint: Some(true),
            ..Default::default()
        })
    }

    fn execution_mode(&self) -> ToolExecutionMode {
        // Like the per-server bridges: MCP calls execute sequentially.
        ToolExecutionMode::Sequential
    }

    fn run(&self, args: &JsonValue, ctx: &ToolContext) -> BoxFuture<'static, ToolResult> {
        let manager = self.manager.clone();
        let kind = self.kind;
        let arguments = args.clone();
        let aborted = ctx.is_aborted();
        Box::pin(async move {
            if aborted {
                return ToolResult::error(
                    "Request was aborted before this tool call could execute",
                );
            }
            match kind {
                McpResourceToolKind::ListResources => {
                    list_mcp_resources(&manager, &arguments).await
                }
                McpResourceToolKind::ListResourceTemplates => {
                    list_mcp_resource_templates(&manager, &arguments).await
                }
                McpResourceToolKind::ReadResource => read_mcp_resource(&manager, &arguments).await,
            }
        })
    }
}

/// The result shape of upstream `jsonResult` / the resource tools' read path:
/// the model-facing `content` plus the `{server, tool}` details and the
/// structured payload.
pub(crate) fn resource_tool_result(
    tool: &str,
    server: Option<&str>,
    content: String,
    payload: JsonValue,
) -> ToolResult {
    let mut result = ToolResult::ok(truncate_middle(&content));
    result.details = Some(serde_json::json!({
        "server": server.unwrap_or(""),
        "tool": tool,
    }));
    result.structured_content = Some(bounded_structured_payload(
        payload,
        MAX_STRUCTURED_RESULT_BYTES,
    ));
    result
}

/// Upstream `jsonResult`: the JSON payload is the model-facing text.
pub(crate) fn resource_json_result(
    tool: &str,
    server: Option<&str>,
    payload: JsonValue,
) -> ToolResult {
    let text = serde_json::to_string(&payload).unwrap_or_else(|_| payload.to_string());
    resource_tool_result(tool, server, text, payload)
}

/// MCP App user interfaces (`ui://` URIs and `profile=mcp-app` MIME types) are
/// left out of listings — only hosts that render them can use them (upstream
/// `isMcpAppResource`).
pub(crate) fn is_mcp_app_resource(uri: &str, mime_type: Option<&str>) -> bool {
    if uri.starts_with("ui://") {
        return true;
    }
    let Some(mime_type) = mime_type else {
        return false;
    };
    // `/;\s*profile\s*=\s*"?mcp-app"?/i`: the parameter must follow a `;`.
    mime_type.split(';').skip(1).any(|parameter| {
        let Some((key, value)) = parameter.split_once('=') else {
            return false;
        };
        key.trim().eq_ignore_ascii_case("profile")
            && value
                .trim()
                .trim_matches('"')
                .eq_ignore_ascii_case("mcp-app")
    })
}

/// One listed resource without `_meta`/icons, tagged with its server
/// (upstream `listed`).
pub(crate) fn listed_resource(
    server: &str,
    resource: &crate::mcp::protocol::McpResource,
) -> JsonValue {
    let mut value = serde_json::json!({
        "server": server,
        "uri": resource.uri,
        "name": resource.name,
    });
    if let Some(title) = &resource.title {
        value["title"] = JsonValue::String(title.clone());
    }
    if let Some(description) = &resource.description {
        value["description"] = JsonValue::String(description.clone());
    }
    if let Some(mime_type) = &resource.mime_type {
        value["mimeType"] = JsonValue::String(mime_type.clone());
    }
    if let Some(size) = resource.size {
        value["size"] = serde_json::json!(size);
    }
    value
}

/// Servers whose live connection offers resources, sorted by name: enabled,
/// connected, and reporting the MCP `resources` capability (upstream
/// `serversWithResources()`). Never connects a server.
pub(crate) async fn live_resource_servers(manager: &McpManager) -> Vec<String> {
    use crate::mcp::manager::ConnectionState;
    let enabled: Vec<String> = manager
        .registry()
        .list()
        .into_iter()
        .filter(|entry| entry.config.is_enabled())
        .map(|entry| entry.name)
        .collect();
    let states = manager.connection_states().await;
    let mut servers = Vec::new();
    for name in enabled {
        if !matches!(states.get(&name), Some(ConnectionState::Connected)) {
            continue;
        }
        if let Ok(client) = manager.get_client(&name).await {
            if client.has_resources() {
                servers.push(name);
            }
        }
    }
    servers.sort();
    servers
}

/// Upstream `findServer`: the named server must be one with resources.
pub(crate) async fn find_resource_server(
    manager: &McpManager,
    name: &str,
) -> Result<String, String> {
    let servers = live_resource_servers(manager).await;
    if servers.iter().any(|server| server == name) {
        return Ok(name.to_owned());
    }
    let available = servers.join(", ");
    Err(format!(
        "MCP server \"{name}\" has no resources{}",
        if available.is_empty() {
            String::new()
        } else {
            format!(". Servers with resources: {available}")
        }
    ))
}

/// One page of one server's resources (upstream `resourcesPage`), MCP App
/// resources filtered out.
pub(crate) async fn list_resource_page(
    manager: &McpManager,
    server: &str,
    cursor: Option<&str>,
) -> Result<(Vec<JsonValue>, Option<String>), crate::mcp::error::McpError> {
    let client = manager.get_client(server).await?;
    let page = client.list_resources(cursor).await?;
    let resources = page
        .resources
        .iter()
        .filter(|resource| !is_mcp_app_resource(&resource.uri, resource.mime_type.as_deref()))
        .map(|resource| listed_resource(server, resource))
        .collect();
    Ok((resources, page.next_cursor))
}

/// Every page of one server's resources (upstream `allResources`), bounded
/// by a page count, a repeated-cursor guard, and a total byte budget. A
/// listing that exceeds a bound fails with an explicit truncation error
/// (surfaced per server by the aggregate tool) instead of accumulating
/// without limit.
pub(crate) async fn all_resources(
    manager: &McpManager,
    server: &str,
) -> Result<Vec<JsonValue>, crate::mcp::error::McpError> {
    let mut resources = Vec::new();
    let mut cursor: Option<String> = None;
    let mut seen_cursors: HashSet<String> = HashSet::new();
    let mut total_bytes = 0usize;
    for _ in 0..MAX_RESOURCE_LIST_PAGES {
        let (page, next) = list_resource_page(manager, server, cursor.as_deref()).await?;
        for item in page {
            total_bytes = total_bytes.saturating_add(serialized_len(&item).unwrap_or(0) + 1);
            if total_bytes > MAX_RESOURCE_LIST_BYTES {
                return Err(crate::mcp::error::McpError::Protocol(format!(
                    "resources/list for server \"{server}\" exceeded the {}-byte ({}) result cap; listing truncated after {} resources",
                    MAX_RESOURCE_LIST_BYTES,
                    frame_cap_label(MAX_RESOURCE_LIST_BYTES),
                    resources.len()
                )));
            }
            resources.push(item);
        }
        match next {
            Some(next) => {
                if !seen_cursors.insert(next.clone()) {
                    return Err(crate::mcp::error::McpError::Protocol(format!(
                        "resources/list for server \"{server}\" returned duplicate cursor: {next}"
                    )));
                }
                cursor = Some(next);
            }
            None => return Ok(resources),
        }
    }
    Err(crate::mcp::error::McpError::Protocol(format!(
        "resources/list for server \"{server}\" exceeded {MAX_RESOURCE_LIST_PAGES} pages"
    )))
}

/// One listed resource template without `_meta`/icons, tagged with its server
/// (upstream `listedTemplate`).
pub(crate) fn listed_template(
    server: &str,
    template: &crate::mcp::protocol::McpResourceTemplate,
) -> JsonValue {
    let mut value = serde_json::json!({
        "server": server,
        "uriTemplate": template.uri_template,
        "name": template.name,
    });
    if let Some(title) = &template.title {
        value["title"] = JsonValue::String(title.clone());
    }
    if let Some(description) = &template.description {
        value["description"] = JsonValue::String(description.clone());
    }
    if let Some(mime_type) = &template.mime_type {
        value["mimeType"] = JsonValue::String(mime_type.clone());
    }
    value
}

/// One page of one server's resource templates (upstream
/// `resourceTemplatesPage`), MCP App templates filtered out. A server without
/// `resources/templates/list` yields an empty page (the client's
/// `withoutTemplates` tolerance).
pub(crate) async fn list_template_page(
    manager: &McpManager,
    server: &str,
    cursor: Option<&str>,
) -> Result<(Vec<JsonValue>, Option<String>), crate::mcp::error::McpError> {
    let client = manager.get_client(server).await?;
    let page = client.list_resource_templates(cursor).await?;
    let templates = page
        .resource_templates
        .iter()
        .filter(|template| {
            !is_mcp_app_resource(&template.uri_template, template.mime_type.as_deref())
        })
        .map(|template| listed_template(server, template))
        .collect();
    Ok((templates, page.next_cursor))
}

/// Every page of one server's resource templates (upstream
/// `allResourceTemplates`), with the same page/byte/repeated-cursor bounds as
/// [`all_resources`].
pub(crate) async fn all_resource_templates(
    manager: &McpManager,
    server: &str,
) -> Result<Vec<JsonValue>, crate::mcp::error::McpError> {
    let mut templates = Vec::new();
    let mut cursor: Option<String> = None;
    let mut seen_cursors: HashSet<String> = HashSet::new();
    let mut total_bytes = 0usize;
    for _ in 0..MAX_RESOURCE_LIST_PAGES {
        let (page, next) = list_template_page(manager, server, cursor.as_deref()).await?;
        for item in page {
            total_bytes = total_bytes.saturating_add(serialized_len(&item).unwrap_or(0) + 1);
            if total_bytes > MAX_RESOURCE_LIST_BYTES {
                return Err(crate::mcp::error::McpError::Protocol(format!(
                    "resources/templates/list for server \"{server}\" exceeded the {}-byte ({}) result cap; listing truncated after {} templates",
                    MAX_RESOURCE_LIST_BYTES,
                    frame_cap_label(MAX_RESOURCE_LIST_BYTES),
                    templates.len()
                )));
            }
            templates.push(item);
        }
        match next {
            Some(next) => {
                if !seen_cursors.insert(next.clone()) {
                    return Err(crate::mcp::error::McpError::Protocol(format!(
                        "resources/templates/list for server \"{server}\" returned duplicate cursor: {next}"
                    )));
                }
                cursor = Some(next);
            }
            None => return Ok(templates),
        }
    }
    Err(crate::mcp::error::McpError::Protocol(format!(
        "resources/templates/list for server \"{server}\" exceeded {MAX_RESOURCE_LIST_PAGES} pages"
    )))
}

/// `list_mcp_resources` (resources.ts:253-277).
pub(crate) async fn list_mcp_resources(manager: &McpManager, args: &JsonValue) -> ToolResult {
    let tool = crate::mcp::registry::LIST_MCP_RESOURCES_TOOL;
    let server = match resource_string_argument(args, "server") {
        Ok(server) => server,
        Err(error) => return ToolResult::error(error),
    };
    let cursor = match resource_string_argument(args, "cursor") {
        Ok(cursor) => cursor,
        Err(error) => return ToolResult::error(error),
    };
    if let Some(server) = server {
        let name = match find_resource_server(manager, &server).await {
            Ok(name) => name,
            Err(error) => return ToolResult::error(error),
        };
        let (resources, next) = match list_resource_page(manager, &name, cursor.as_deref()).await {
            Ok(page) => page,
            Err(error) => return ToolResult::error(error.to_string()),
        };
        let mut payload = serde_json::json!({ "server": name, "resources": resources });
        if let Some(next) = next {
            payload["nextCursor"] = JsonValue::String(next);
        }
        return resource_json_result(tool, Some(&name), payload);
    }
    if cursor.is_some() {
        return ToolResult::error("cursor can only be used when a server is specified");
    }
    let servers = live_resource_servers(manager).await;
    let mut resources = Vec::new();
    let mut errors = Vec::new();
    let mut total_bytes = 0usize;
    for server in servers {
        match all_resources(manager, &server).await {
            Ok(items) => {
                let items_bytes = items
                    .iter()
                    .map(|item| serialized_len(item).unwrap_or(0) + 1)
                    .sum::<usize>();
                if total_bytes.saturating_add(items_bytes) > MAX_RESOURCE_LIST_BYTES {
                    errors.push(serde_json::json!({
                        "server": server,
                        "error": format!(
                            "aggregate resource listing exceeded the {}-byte ({}) cap; this and remaining servers were not listed",
                            MAX_RESOURCE_LIST_BYTES,
                            frame_cap_label(MAX_RESOURCE_LIST_BYTES)
                        ),
                    }));
                    break;
                }
                total_bytes = total_bytes.saturating_add(items_bytes);
                resources.extend(items);
            }
            Err(error) => errors.push(serde_json::json!({
                "server": server,
                "error": error.to_string(),
            })),
        }
    }
    let mut payload = serde_json::json!({ "resources": resources });
    if !errors.is_empty() {
        payload["errors"] = JsonValue::Array(errors);
    }
    resource_json_result(tool, None, payload)
}

/// `list_mcp_resource_templates` (resources.ts:279-300). Mirrors
/// [`list_mcp_resources`] over `resources/templates/list`.
pub(crate) async fn list_mcp_resource_templates(
    manager: &McpManager,
    args: &JsonValue,
) -> ToolResult {
    let tool = crate::mcp::registry::LIST_MCP_RESOURCE_TEMPLATES_TOOL;
    let server = match resource_string_argument(args, "server") {
        Ok(server) => server,
        Err(error) => return ToolResult::error(error),
    };
    let cursor = match resource_string_argument(args, "cursor") {
        Ok(cursor) => cursor,
        Err(error) => return ToolResult::error(error),
    };
    if let Some(server) = server {
        let name = match find_resource_server(manager, &server).await {
            Ok(name) => name,
            Err(error) => return ToolResult::error(error),
        };
        let (templates, next) = match list_template_page(manager, &name, cursor.as_deref()).await {
            Ok(page) => page,
            Err(error) => return ToolResult::error(error.to_string()),
        };
        let mut payload = serde_json::json!({ "server": name, "resourceTemplates": templates });
        if let Some(next) = next {
            payload["nextCursor"] = JsonValue::String(next);
        }
        return resource_json_result(tool, Some(&name), payload);
    }
    if cursor.is_some() {
        return ToolResult::error("cursor can only be used when a server is specified");
    }
    let servers = live_resource_servers(manager).await;
    let mut templates = Vec::new();
    let mut errors = Vec::new();
    let mut total_bytes = 0usize;
    for server in servers {
        match all_resource_templates(manager, &server).await {
            Ok(items) => {
                let items_bytes = items
                    .iter()
                    .map(|item| serialized_len(item).unwrap_or(0) + 1)
                    .sum::<usize>();
                if total_bytes.saturating_add(items_bytes) > MAX_RESOURCE_LIST_BYTES {
                    errors.push(serde_json::json!({
                        "server": server,
                        "error": format!(
                            "aggregate resource-template listing exceeded the {}-byte ({}) cap; this and remaining servers were not listed",
                            MAX_RESOURCE_LIST_BYTES,
                            frame_cap_label(MAX_RESOURCE_LIST_BYTES)
                        ),
                    }));
                    break;
                }
                total_bytes = total_bytes.saturating_add(items_bytes);
                templates.extend(items);
            }
            Err(error) => errors.push(serde_json::json!({
                "server": server,
                "error": error.to_string(),
            })),
        }
    }
    let mut payload = serde_json::json!({ "resourceTemplates": templates });
    if !errors.is_empty() {
        payload["errors"] = JsonValue::Array(errors);
    }
    resource_json_result(tool, None, payload)
}

/// `read_mcp_resource` (resources.ts:302-350).
pub(crate) async fn read_mcp_resource(manager: &McpManager, args: &JsonValue) -> ToolResult {
    let tool = crate::mcp::registry::READ_MCP_RESOURCE_TOOL;
    let server = match resource_string_argument(args, "server") {
        Ok(server) => server,
        Err(error) => return ToolResult::error(error),
    };
    let Some(server) = server else {
        return ToolResult::error("server must be provided");
    };
    let uri = match resource_string_argument(args, "uri") {
        Ok(uri) => uri,
        Err(error) => return ToolResult::error(error),
    };
    let Some(uri) = uri else {
        return ToolResult::error("uri must be provided");
    };
    let name = match find_resource_server(manager, &server).await {
        Ok(name) => name,
        Err(error) => return ToolResult::error(error),
    };
    let client = match manager.get_client(&name).await {
        Ok(client) => client,
        Err(error) => return ToolResult::error(error.to_string()),
    };
    let result = match client.read_resource(&uri).await {
        Ok(result) => result,
        Err(error) => return ToolResult::error(error.to_string()),
    };
    let mut text = String::new();
    let mut text_truncated = false;
    for contents in &result.contents {
        // Several contents (for example a directory) are labeled with their
        // URIs (upstream `readResource`).
        if result.contents.len() > 1 {
            let label = format!("{}:\n", contents.uri);
            if !append_bounded(&mut text, &label, MAX_STRUCTURED_RESULT_BYTES) {
                text_truncated = true;
                break;
            }
        }
        let block = crate::mcp::protocol::ContentBlock {
            kind: "resource".to_owned(),
            resource: Some(contents.clone()),
            ..Default::default()
        };
        if !append_bounded(
            &mut text,
            &block_to_text(&block),
            MAX_STRUCTURED_RESULT_BYTES,
        ) {
            text_truncated = true;
            break;
        }
        if !text.ends_with('\n') && !append_bounded(&mut text, "\n", MAX_STRUCTURED_RESULT_BYTES) {
            text_truncated = true;
            break;
        }
    }
    if text_truncated {
        text.push_str(&format!(
            "\n[... resource content truncated at the {}-byte ({}) cap ...]",
            MAX_STRUCTURED_RESULT_BYTES,
            frame_cap_label(MAX_STRUCTURED_RESULT_BYTES)
        ));
    }
    let text = if text.trim().is_empty() {
        format!("Resource {uri} is empty.")
    } else {
        text.trim_end().to_owned()
    };
    let payload = serde_json::json!({
        "server": name,
        "uri": uri,
        "contents": result.contents,
    });
    resource_tool_result(tool, Some(&name), text, payload)
}
