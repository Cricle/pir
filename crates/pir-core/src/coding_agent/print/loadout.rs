use super::*;

impl PrintToolLoadout {
    /// The provider tool definitions this loadout declares: the declared set
    /// with the [`crate::agent::tool_execution::AgentTool::prepare_loadout`]
    /// changes applied — description rewrites, and the hidden declarations
    /// left out of the request while their tools stay active and callable
    /// (upstream `_applyToolLoadout` + `_installHiddenDeclarationsProjection`,
    /// agent-session.ts:1580-1625).
    ///
    /// The array ORDER is the ACTIVE-SET order (`self.declared`, itself
    /// `active` order), the same order the system prompt's `<tools>` section
    /// lists (upstream `_applyToolLoadout` walks `getActiveToolNames()` and
    /// `system-prompt.ts` lists `selectedTools`; both preserve the caller's
    /// selection order). Rebuilding a filtered registry and reading its
    /// name-sorted `iter()` here re-sorted the declarations by name, so the
    /// prompt and the wire disagreed (PIR-BIN-064). The registry stays
    /// deterministic for the UNORDERED paths ([`ToolRegistry::names`] /
    /// [`ToolRegistry::iter`]).
    pub fn definitions(&self) -> Vec<pir_ai_types::Tool> {
        let declared = crate::agent::tool_execution::declared_tools(&self.registry, &self.declared);
        crate::agent::tool_execution::declared_tool_definitions(
            &declared,
            &self.descriptions,
            &self.hidden_declarations,
        )
    }

    /// Every registered tool as a typed definition, in registry order.
    ///
    /// This is the `SessionService::all_tools()` answer: the tools a native
    /// plugin may enumerate (the `mode` builtin decides what to HIDE from it,
    /// `mcp` derives its exposure surface from it). It is the registry, not the
    /// declaration — a hidden or inactive tool is still enumerated, otherwise
    /// hiding could never be expressed.
    pub fn tool_surface(&self) -> Arc<[crate::plugins::services::ToolInfo]> {
        let defs: Vec<crate::plugins::services::ToolInfo> =
            crate::coding_agent::tools::tool_definitions(&self.registry)
                .into_iter()
                .map(|tool| {
                    crate::plugins::services::ToolInfo::core(
                        tool.name,
                        tool.description,
                        tool.parameters,
                    )
                })
                .collect();
        Arc::from(defs)
    }
}
