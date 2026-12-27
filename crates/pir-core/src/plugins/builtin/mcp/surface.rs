use super::*;

/// The namespace a server's tools register under (`mcp__<server>`, with the
/// server name as its alias — the same shape [`McpToolBridge::new`] declares
/// for the bridged tools, and what `describeNamespace("docs")` resolves).
pub fn mcp_server_namespace(server: &str) -> ToolNamespace {
    ToolNamespace {
        name: crate::mcp::registry::mcp_namespace(server),
        aliases: vec![server.to_owned()],
        description: None,
        instructions: None,
    }
}

/// Whether a call that reaches `reach` needs `server` under the D23 namespace
/// ALIAS rule, on top of upstream's [`reaches_server`]: a word that NAMES the
/// server's namespace — its name or one of its aliases (`aliases: [server]`),
/// as written or as the same script identifier (upstream `isNamespaceName`,
/// [`crate::plugins::builtin::namespace_matches`]) — reaches the server too. A JS
/// extension tool that declares `reachesTools: () => ["docs"]` (the server
/// name it knows) therefore waits for the `docs` server exactly as one
/// declaring `["mcp__docs"]` does; `dev_radius` and `dev-radius` name the same
/// server.
///
/// Upstream's rule stays authoritative (words may over-match); this is the
/// narrowing gap the JS-side reach declaration needs to be able to use the
/// server name at all.
pub fn reaches_server_by_alias(reach: &ToolReach, server: &str) -> bool {
    let words = match reach {
        ToolReach::All => return true,
        ToolReach::Names(words) => words,
    };
    let namespace = mcp_server_namespace(server);
    words
        .iter()
        .any(|word| crate::plugins::builtin::namespace_matches(&namespace, word))
}

/// The surfaces of a server config under upstream's defaults: its base
/// exposure (default `codemode`) plus every per-tool override (upstream
/// `configuredExposures`, index.ts:140-142; a set there, a de-duplicated list
/// here).
///
/// Kept for callers that do not carry the file-level `builtinTools` flag;
/// [`configured_exposures_with_builtin_tools`] is the flag-aware form.
pub fn configured_exposures(config: &McpServerConfig) -> Vec<McpExposure> {
    configured_exposures_with_builtin_tools(config, false)
}

/// [`configured_exposures`] with the `mcp.json` `builtinTools` flag: when
/// true (pir's default), a server without an explicit `exposure` resolves to
/// `direct`. Per-tool `toolExposure` overrides are unaffected.
pub fn configured_exposures_with_builtin_tools(
    config: &McpServerConfig,
    builtin_tools: bool,
) -> Vec<McpExposure> {
    config.configured_exposures(builtin_tools)
}

/// The widest config exposure among `configs` under upstream's defaults, in
/// upstream `syncResourceTools`' precedence (`direct` > `codemode` >
/// `deferred`; the base exposure, `exposureOf`, decides); `None` for an
/// empty list or a list of `hidden`-base configs (the resource tools then
/// register `hidden`).
///
/// Kept for callers that do not carry the file-level `builtinTools` flag;
/// the plugin's own path resolves each server's flag and calls
/// [`crate::config::mcp::effective_resource_exposure_for`].
pub fn resource_exposure(configs: &[McpServerConfig]) -> Option<McpExposure> {
    crate::config::mcp::effective_resource_exposure(configs, false)
}

/// The server that owns a registry tool name, resolved by re-running the
/// per-server name assignment over the discovered snapshot (upstream
/// `toolOwners`, index.ts:377/1205). `None` for a name no discovered tool maps
/// to; the assignment is deterministic, so the owner matches the name the
/// plugin registered (hash-suffixed collisions included).
pub fn mcp_tool_owner(
    discovered: &std::collections::BTreeMap<String, Vec<DiscoveredTool>>,
    tool_name: &str,
) -> Option<String> {
    for (server, tools) in discovered {
        let names: Vec<String> = tools.iter().map(|tool| tool.tool.name.clone()).collect();
        if crate::mcp::registry::assign_mcp_tool_names(server, &names)
            .iter()
            .any(|name| name == tool_name)
        {
            return Some(server.clone());
        }
    }
    None
}

impl DiscoveryActivation {
    /// Whether at least one enabled server's configured exposure cannot be
    /// reached through the `reachable` active set (the tools this decision
    /// activates already applied). Each exposure is checked independently:
    /// a codemode server needs an active reaching `codemode` tool, and a
    /// deferred server needs an active reaching `tool_search` tool — the
    /// presence of one says nothing about the other. This is the session's
    /// one-shot "unreachable" warning gate.
    pub fn has_unreachable_discovery(&self, reachable: &[String]) -> bool {
        let codemode_reachable = self.has_codemode
            && reachable
                .iter()
                .any(|name| name == crate::plugins::builtin::CODEMODE_TOOL_NAME);
        let tool_search_reachable = self.has_tool_search
            && reachable
                .iter()
                .any(|name| name == crate::plugins::builtin::TOOL_SEARCH_TOOL_NAME);
        (self.needs_codemode && !codemode_reachable)
            || (self.needs_tool_search && !tool_search_reachable)
    }
}

/// Evaluate a JS extension tool's live `reachesTools` hook for one call
/// (upstream `tool.reachesTools?.(event.input)`) through the runtime's
/// synchronous eval channel. `Ok(None)` is upstream's `undefined` — the hook
/// declares no reach for this call; `Err` means the probe could not answer
/// (thrown hook, Promise answer, dead runtime) and the caller falls back to the
/// registry-export snapshot.
pub(crate) async fn js_call_reach(
    runtime: &crate::extensions::ExtensionHandle,
    tool_name: &str,
    input: &JsonValue,
) -> Result<Option<ToolReach>, String> {
    let literal = |value: &JsonValue| -> Result<String, String> {
        serde_json::to_string(value).map_err(|error| error.to_string())
    };
    // Both arguments travel as JS string literals; the input is the call's JSON
    // text, parsed back inside the prelude.
    let name = literal(&JsonValue::String(tool_name.to_owned()))?;
    let input_json = literal(&JsonValue::String(
        serde_json::to_string(input).map_err(|error| error.to_string())?,
    ))?;
    let code = format!("globalThis.__pir_callToolReach({name}, {input_json})");
    let value = runtime
        .eval_json(&code)
        .await
        .map_err(|error| format!("reachesTools probe failed: {error}"))?;
    if value.get("error").and_then(JsonValue::as_str).is_some() {
        return Err(format!("reachesTools hook failed: {value}"));
    }
    Ok(match value {
        JsonValue::String(text) if text == "all" => Some(ToolReach::All),
        JsonValue::String(_) => Some(ToolReach::Names(Vec::new())),
        JsonValue::Array(items) => Some(ToolReach::Names(
            items
                .iter()
                .filter_map(|item| match item {
                    JsonValue::String(text) => Some(text.clone()),
                    _ => None,
                })
                .collect(),
        )),
        _ => None,
    })
}

// ---------------------------------------------------------------------------
// The tool bridge
// ---------------------------------------------------------------------------
