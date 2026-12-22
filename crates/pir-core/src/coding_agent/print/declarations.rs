use super::*;

/// [`print_tool_loadout`] with an explicit performance profile. The wrapper
/// above keeps the historical env-only call sites/tests on the same path.
#[allow(clippy::too_many_arguments)]
pub fn print_tool_loadout_with_profile(
    mut registry: ToolRegistry,
    settings_default_tools: Option<&[String]>,
    cli_tools: &[String],
    cli_exclude_tools: &[String],
    no_tools: bool,
    no_builtin_tools: bool,
    profile: crate::config::settings::PerformanceProfile,
) -> Result<PrintToolLoadout, String> {
    // Plain names and `*` glob patterns both match here (upstream
    // settings-manager validation; `?` is a literal character, matching is
    // case-sensitive — `toolPatternRegExp`, mcp-servers.ts:12-24). The
    // selection is the DECLARED set: an MCP tool no entry names or matches
    // stays registered but undeclared (upstream `_isActivatable`,
    // agent-session.ts:1548-1558).
    //
    // The registry is threaded in as registration FACTS, not just names: the
    // exclude-only and `--no-builtin-tools` bases are upstream
    // `_isActivatedOnRegistration` rules (`direct`/`model-only` exposure and
    // `defaultActive !== false`, agent-session.ts:3608-3613, 3632-3634), so a
    // denylist keeps the default-active plugin tools instead of
    // un-declaring them (D4) and `--no-builtin-tools` keeps only the
    // registration-active ones (D2).
    let available_tools =
        crate::coding_agent::tool_selection::AvailableTool::from_registry(&registry);
    let selection =
        crate::coding_agent::tool_selection::resolve_tool_selection_with_availability_and_profile(
            settings_default_tools,
            cli_tools,
            cli_exclude_tools,
            no_tools,
            no_builtin_tools,
            &available_tools,
            // Base for the settings/modifier paths stays the upstream
            // `DEFAULT_TOOL_NAMES`; the exclude-only and `--no-builtin-tools`
            // paths derive their base from the registry's registration facts.
            &crate::config::settings::DEFAULT_TOOL_NAMES,
            profile,
        )?;

    // Exposure model (upstream tool-exposure semantics): `hidden` tools are
    // registered but unreachable — dropped entirely; `codemode`/`deferred`
    // tools stay callable but are NOT declared to the model.
    registry.remove_exposure(crate::agent::tool_execution::ToolExposure::Hidden);
    // The selection names ARE the active override (upstream
    // `initialActiveToolNames` / `setActiveTools`); `active_names` keeps the
    // registered, non-hidden ones in selection order.
    let active = match selection.as_ref() {
        Some(resolved) => registry.active_names(Some(&resolved.enabled)),
        None => registry.active_names(None),
    };
    let declared: Vec<String> = crate::agent::tool_execution::declared_tools(&registry, &active)
        .iter()
        .map(|tool| tool.name().to_owned())
        .collect();
    // Callability is the registry-wide view, NOT the selected names: the
    // session host hands the loop exactly this set
    // (`build_tool_loadout` → `LoopDeps::nested_callable`), so print must too.
    let callable: std::collections::BTreeSet<String> =
        crate::agent::tool_execution::callable_tools(&registry, &active)
            .iter()
            .map(|tool| tool.name().to_owned())
            .collect();

    // Loadout hooks (upstream `_applyToolLoadout`, agent-session.ts:1580-1625):
    // every declared tool's `prepareLoadout` may rewrite descriptions and hide
    // declarations from requests while the tools stay active and callable.
    // The session host runs the same fan-out in
    // `AgentSession::build_tool_loadout`; without it here, codemode's
    // `mode: "only"` hidden declarations (the whole point of the mode) never
    // reached a print request and the direct tools stayed declared.
    //
    // Only the Rust hooks run: this seam is synchronous while JS hooks need
    // the async runtime round trip. The two in-tree hook users (`codemode`,
    // the shell warm-ups) are Rust, so the declaration set is complete; a JS
    // `prepareLoadout` remains unrouted in print (audit W16-D7).
    let (descriptions, hidden_declarations) = loadout_hook_changes(&registry, &active);
    // The hidden declarations stay active and callable, but the prompt's tool
    // list/rules and the request declarations leave them out (upstream
    // `hiddenTools: [..._hiddenDeclarations]`, agent-session.ts:1727).
    let declared_set: std::collections::BTreeSet<&str> =
        declared.iter().map(String::as_str).collect();
    let mut hidden: Vec<String> = registry
        .iter()
        .map(|tool| tool.name().to_string())
        .filter(|name| !declared_set.contains(name.as_str()))
        .collect();
    let not_already_hidden: Vec<String> = hidden_declarations
        .iter()
        .filter(|name| !hidden.iter().any(|hidden| hidden == *name))
        .cloned()
        .collect();
    hidden.extend(not_already_hidden);
    Ok(PrintToolLoadout {
        registry,
        active,
        declared,
        callable,
        hidden,
        hidden_declarations,
        descriptions,
    })
}
