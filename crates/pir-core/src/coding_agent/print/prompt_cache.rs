use super::*;

impl PrintPromptCache {
    /// Capture the invocation's discovery inputs. They are the exact values
    /// `run_print` reads once before the loop, so a rebuild is a pure
    /// re-render (no disk IO).
    pub fn new(
        preamble_override: Option<String>,
        append: Vec<String>,
        project_files: Vec<(PathBuf, String)>,
        skills: Vec<crate::skills::SkillInfo>,
        cwd: PathBuf,
        package_dir: Option<PathBuf>,
    ) -> Self {
        Self::new_with_mcp_servers(PrintPromptCacheInputs {
            preamble_override,
            append,
            project_files,
            skills,
            cwd,
            package_dir,
            mcp_servers: None,
        })
    }

    /// [`Self::new`] with the invocation's `mcp_servers` section (see
    /// [`crate::coding_agent::context::mcp_servers_prompt_section`]).
    ///
    /// `run_print` renders it once after `session_start` from the MCP
    /// manager's synchronous status snapshot; [`Self::sync`] re-reads it per
    /// prompt through [`Self::set_mcp_servers`], so a `pending` -> `ready`
    /// transition lands on the next prompt.
    pub fn new_with_mcp_servers(inputs: PrintPromptCacheInputs) -> Self {
        Self::new_with_mcp_servers_and_rules(inputs, true)
    }

    /// [`Self::new_with_mcp_servers`] with the advisory-rule switch: `false`
    /// on the `efficient` performance profile omits only the final self-check
    /// bullet; the three enforced rules stay.
    pub fn new_with_mcp_servers_and_rules(
        inputs: PrintPromptCacheInputs,
        self_check: bool,
    ) -> Self {
        Self {
            preamble_override: inputs.preamble_override,
            append: inputs.append,
            project_files: inputs.project_files,
            skills: inputs.skills,
            cwd: inputs.cwd,
            package_dir: inputs.package_dir,
            mcp_servers: inputs.mcp_servers,
            self_check,
            rendered: None,
        }
    }

    /// Refresh the `mcp_servers` section from the manager's current
    /// synchronous snapshot (upstream re-renders it on every
    /// `before_agent_start`). Cheap and IO-free; a change re-renders on the
    /// next [`Self::sync`], an unchanged section keeps the cached bytes.
    pub fn set_mcp_servers(&mut self, mcp_servers: Option<String>) {
        self.mcp_servers = mcp_servers;
    }

    /// The `before_agent_start.systemPromptOptions` object for this prompt
    /// (the print twin of `AgentSession::system_prompt_options_snapshot`):
    /// the same declared/hidden tool surface, tool snippets/guidelines,
    /// discovered context files/skills, preamble/addenda, MCP custom section
    /// and cwd the renderer below uses. A handler may mutate it in place; the
    /// shared dispatch re-renders it with the ordered builder. No disk IO and
    /// no mutation of the cached prompt.
    pub fn system_prompt_options(
        &self,
        registry: &ToolRegistry,
        active: &[String],
        cell: Option<&[String]>,
        plugin_hidden: &[String],
    ) -> JsonValue {
        use crate::extensions::system_prompt_options::{
            ContextFileOption, SkillOption, SystemPromptOptions,
        };

        let effective: &[String] = match cell {
            Some(names) if names != active => names,
            _ => active,
        };
        let (_, hidden) = print_prompt_state(registry, effective, plugin_hidden);
        let mut tool_snippets = std::collections::BTreeMap::new();
        let mut tool_guidelines = std::collections::BTreeMap::new();
        for tool in registry.iter() {
            let info = crate::system_prompt::ToolInfo::from_agent_tool(tool.as_ref());
            if let Some(snippet) = info.snippet.as_deref().map(str::trim) {
                if !snippet.is_empty() {
                    tool_snippets.insert(info.name.clone(), snippet.to_owned());
                }
            }
            if !info.guidelines.is_empty() {
                tool_guidelines.insert(info.name.clone(), info.guidelines.clone());
            }
        }
        let mut sections = serde_json::Map::new();
        for (name, content) in
            crate::coding_agent::context::mcp_custom_sections(self.mcp_servers.as_deref())
        {
            if !content.is_empty() {
                sections.insert(name, JsonValue::String(content));
            }
        }
        let options = SystemPromptOptions {
            custom_prompt: self.preamble_override.clone(),
            force_system_prompt: None,
            // The ACTIVE selection, not the declared-only surface: this is the
            // value AgentSession's `system_prompt_options_snapshot` exposes
            // (`selected_tools: active`), so codemode/deferred/hidden tools
            // are visible to handlers in both hosts. `hidden_tools` below
            // still describes the declared-vs-registered difference.
            selected_tools: effective.to_vec(),
            hidden_tools: hidden,
            tool_snippets,
            tool_guidelines,
            prompt_guidelines: Vec::new(),
            append_system_prompt: self.append.join("\n\n"),
            sections,
            cwd: self.cwd.display().to_string(),
            context_files: self
                .project_files
                .iter()
                .map(|(path, content)| ContextFileOption {
                    path: path.display().to_string(),
                    content: content.clone(),
                })
                .collect(),
            skills: self.skills.iter().map(SkillOption::from_skill).collect(),
        };
        options.to_json()
    }

    /// The system prompt for one prompt run.
    ///
    /// `active` is the loadout's resolved selection (the active-set cell's
    /// seed); `cell` is that cell, exactly as [`print_request_definitions`]
    /// receives it — `None` or the seed means "the first build". The first
    /// call is the invocation's first prompt, and its bytes are the pre-cache
    /// build's: same discovery inputs, and the same declared set the loadout
    /// declared (`declared == active` for a resolved selection, with the same
    /// order).
    pub fn sync(
        &mut self,
        registry: &ToolRegistry,
        active: &[String],
        cell: Option<&[String]>,
        plugin_hidden: &[String],
    ) -> String {
        let effective: &[String] = match cell {
            Some(names) if names != active => names,
            _ => active,
        };
        if let Some(rendered) = &self.rendered {
            if rendered.active == effective
                && rendered.plugin_hidden == plugin_hidden
                && rendered.mcp_servers == self.mcp_servers
            {
                // Steady state: the registry and the hooks are fixed for the
                // invocation, so the same active set, plugin declaration filter
                // and MCP section cannot render differently.
                return rendered.prompt.clone();
            }
        }
        let (declared, hidden) = print_prompt_state(registry, effective, plugin_hidden);
        // The cache key is the DECLARED surface (declared names + hidden
        // declarations): an active-set change that only adds a name the
        // registry does not declare leaves the prompt identical, so reuse it.
        if self.rendered.as_ref().is_some_and(|rendered| {
            rendered.declared == declared
                && rendered.hidden == hidden
                && rendered.plugin_hidden == plugin_hidden
                && rendered.mcp_servers == self.mcp_servers
        }) {
            if let Some(rendered) = self.rendered.as_mut() {
                rendered.active = effective.to_vec();
                return rendered.prompt.clone();
            }
        }
        let tools: Vec<crate::system_prompt::ToolInfo> = declared
            .iter()
            .filter_map(|name| registry.get(name))
            .map(|tool| crate::system_prompt::ToolInfo::from_agent_tool(tool.as_ref()))
            .collect();
        let sections = crate::system_prompt::build_system_prompt_sections_with_rules(
            &crate::system_prompt::SystemPromptInput {
                preamble_override: self.preamble_override.clone(),
                append: self.append.clone(),
                tools: &tools,
                hidden_tools: &hidden,
                project_files: &self.project_files,
                skills: &self.skills,
                cwd: &self.cwd,
                package_dir: self.package_dir.as_deref(),
                custom_sections: crate::coding_agent::context::mcp_custom_sections(
                    self.mcp_servers.as_deref(),
                ),
            },
            crate::system_prompt::PromptRuleOptions {
                self_check: self.self_check,
            },
        );
        let prompt = render_sections(&sections);
        self.rendered = Some(PrintedPrompt {
            active: effective.to_vec(),
            declared,
            hidden,
            plugin_hidden: plugin_hidden.to_vec(),
            mcp_servers: self.mcp_servers.clone(),
            prompt: prompt.clone(),
            sections,
        });
        prompt
    }

    /// The structured sections of the last rendered prompt (`None` before the
    /// first [`Self::sync`]). The session's first system message records them
    /// so the stored prompt shape matches pi's.
    pub fn sections(&self) -> Option<&crate::system_prompt::SystemPromptSections> {
        self.rendered.as_ref().map(|rendered| &rendered.sections)
    }
}
