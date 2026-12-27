use super::*;

impl AgentSession {
    // ------------------------------------------------------------------
    // Extension runtime integration
    // ------------------------------------------------------------------

    /// The effective system prompt string (empty when unset), as
    /// `ctx.getSystemPrompt()` and the `before_agent_start` event report it.
    pub(in crate::agent_session) fn effective_system_prompt(&self) -> String {
        self.system_prompt_snapshot().unwrap_or_default()
    }

    /// A clone of the active system prompt (thread-safe snapshot; `None`
    /// when the host left the prompt to the context builder and no resources
    /// were installed).
    pub fn system_prompt_snapshot(&self) -> Option<String> {
        self.system_prompt
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
    }

    /// The structured sections the live context-derived prompt was rendered
    /// from (upstream `getCurrentSystemMessage(...).sections` on the prompt
    /// the transcript's leading system message carries). `None` for a session
    /// whose host supplied an explicit prompt (that string is opaque and has
    /// no section split).
    pub(in crate::agent_session) fn prompt_sections_snapshot(
        &self,
    ) -> Option<crate::system_prompt::SystemPromptSections> {
        self.prompt_context
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .as_ref()
            .map(|cache| cache.sections.clone())
    }

    /// The normalized `BuildSystemPromptOptions` the current system prompt was
    /// derived from (upstream `_baseSystemPromptOptions`,
    /// `agent-session.ts:1735-1750`), in the mutable event shape
    /// `before_agent_start.systemPromptOptions` carries
    /// (`extensions/types.ts:932-938`).
    ///
    /// The object is rebuilt from the SAME inputs the live prompt renders:
    /// the declared/hidden tool set (with every registered tool's snippet and
    /// guidelines), discovered context files and skills, the preamble and
    /// addendum (recovered from the live prompt — the prompt cache's private
    /// fields are the builder's), the MCP custom section and the working
    /// directory. A caller-supplied prompt is reported as `customPrompt`.
    ///
    /// The snapshot is cached on the extension runtime keyed by the live
    /// prompt + declared set + MCP section, so resource discovery runs only
    /// when one of those changes (a steady turn reuses the pushed object,
    /// exactly like upstream holds the resource loader's already-loaded
    /// resources).
    ///
    /// Known limitation: the SDK-only `append_derived_system_prompt` text is
    /// appended AFTER the rendered prompt rather than as a tagged section, so
    /// it is not recoverable into the `appendSystemPrompt` option field. A
    /// handler that mutates `systemPromptOptions` therefore re-renders without
    /// that trailing SDK addendum. The CLI `--system-prompt` /
    /// `--append-system-prompt` forms render as the preamble/`addendum`
    /// section and ARE recovered.
    pub(in crate::agent_session) fn system_prompt_options_snapshot(&self) -> JsonValue {
        use crate::extensions::system_prompt_options::{
            ContextFileOption, SkillOption, SystemPromptOptions,
        };

        let plugins = self.plugins.as_deref();
        // The JS runtime is the consumer that can mutate the object. Without
        // one, the snapshot still backs native handlers, but resource
        // discovery is skipped (it would be pure cost for a no-JS session).
        let full = self.extensions.is_some();
        let registry = match plugins {
            Some(plugins) => self.merged_tool_registry(plugins),
            None => std::sync::Arc::new((*self.tools).clone()),
        };
        let active = self.resolve_active_names(&registry, plugins);
        let mcp_servers =
            crate::coding_agent::context::mcp_servers_prompt_section(self.plugins.as_deref());
        let live_prompt = self.effective_system_prompt();
        let key = format!(
            "{}\u{1f}{}\u{1f}{}\u{1f}{}",
            if full { "full" } else { "lite" },
            live_prompt,
            active.join("\u{1f}"),
            mcp_servers.clone().unwrap_or_default(),
        );
        if let Some(handle) = &self.extensions {
            if let Some((cached_key, options)) = handle.system_prompt_options() {
                if cached_key == key {
                    return options;
                }
            }
        }

        let hidden = rust_hidden_declarations(registry.as_ref(), &active);
        // Upstream `_rebuildSystemPrompt` fills the snippet/guideline maps from
        // EVERY registered tool (not only the selected ones): a handler may
        // add a name to `selectedTools` and expect its snippet available.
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
        let (files, skills) = if full {
            let options = crate::coding_agent::context::ContextOptions {
                disabled: !crate::coding_agent::context::context_files_enabled(),
                agent_dir: &self.agent_dir,
                package_dir: self.package_dir.as_deref(),
                max_total_bytes: self.performance.effective_context_files_max_bytes(),
            };
            (
                crate::coding_agent::context::resolve_context_files_with(&self.cwd, &options),
                crate::coding_agent::context::discover_prompt_skills_with(&self.cwd, &options),
            )
        } else {
            (Vec::new(), Vec::new())
        };
        // Recover the preamble/addendum inputs from the live prompt. For a
        // context-derived prompt the head before the first tagged section IS
        // the preamble; compare it with the builder's default preamble to
        // decide whether `customPrompt` is set. A caller-supplied prompt is
        // opaque and becomes `customPrompt` wholesale.
        let (custom_prompt, append_system_prompt) = if self.context_derived_prompt {
            let (head, _) = split_prompt_head(&live_prompt);
            let default_head = SystemPromptOptions {
                cwd: self.cwd.display().to_string(),
                ..SystemPromptOptions::default()
            }
            .render_with_rules(
                self.package_dir.as_deref(),
                self.performance.profile()
                    != crate::config::settings::PerformanceProfile::Efficient,
            );
            let (default_head, _) = split_prompt_head(&default_head);
            let custom = if head.is_empty() || head == default_head {
                None
            } else {
                Some(head.to_owned())
            };
            (
                custom,
                extract_tagged_section(&live_prompt, "addendum").unwrap_or_default(),
            )
        } else {
            (
                self.system_prompt_snapshot()
                    .filter(|prompt| !prompt.is_empty()),
                String::new(),
            )
        };

        let mut sections = serde_json::Map::new();
        for (name, content) in
            crate::coding_agent::context::mcp_custom_sections(mcp_servers.as_deref())
        {
            if !content.is_empty() {
                sections.insert(name, JsonValue::String(content));
            }
        }

        let options = SystemPromptOptions {
            custom_prompt,
            force_system_prompt: None,
            selected_tools: active,
            hidden_tools: hidden,
            tool_snippets,
            tool_guidelines,
            prompt_guidelines: Vec::new(),
            append_system_prompt,
            sections,
            cwd: self.cwd.display().to_string(),
            context_files: files
                .into_iter()
                .map(|(path, content)| ContextFileOption {
                    path: path.display().to_string(),
                    content,
                })
                .collect(),
            skills: skills.iter().map(SkillOption::from_skill).collect(),
        };
        let options = options.to_json();
        if let Some(handle) = &self.extensions {
            handle.update_system_prompt_options(options.clone(), key);
        }
        options
    }

    /// Execute custom `BashOperations` returned by a `user_bash` handler
    /// (upstream `executeBash(command, onChunk, {operations})`,
    /// agent-session.ts:3901-3928; rpc-mode.ts:579-583 and interactive-mode
    /// pass the handler's `operations` straight into it).
    ///
    /// Streams each output chunk through the live `bash_execution_update`
    /// session event (and `on_chunk`), records the result like a local `!`
    /// command, and returns the [`BashResult`] the host surfaces. This is the
    /// shared host path every `!` surface should call for
    /// [`UserBashOutcome::Operations`]; the TUI/RPC match arms are the only
    /// remaining wiring points (their files are owned by another lane).
    pub async fn execute_user_bash_operations(
        &self,
        operations: &JsonValue,
        command: &str,
        exclude_from_context: bool,
        on_chunk: Option<super::bash::BashChunkCallback>,
        generation: u64,
    ) -> BashResult {
        let events = self.session_events.clone();
        let sink: std::sync::Arc<dyn Fn(&str) + Send + Sync> =
            std::sync::Arc::new(move |delta: &str| {
                emit_session_event_to(
                    &events,
                    SessionEvent::BashExecutionUpdate {
                        id: None,
                        delta: delta.to_owned(),
                    },
                );
                if let Some(on_chunk) = &on_chunk {
                    on_chunk(delta);
                }
            });
        let outcome = match self.extensions_handle() {
            Some(handle) => {
                crate::extensions::user_bash::execute(handle, operations, command, &self.cwd, sink)
                    .await
            }
            None => crate::extensions::user_bash::BashOperationsResult {
                error: Some(
                    "custom bash operations require the JS extension runtime, which this \
session does not have"
                        .to_owned(),
                ),
                ..crate::extensions::user_bash::BashOperationsResult::default()
            },
        };
        let mut output = outcome.output;
        if let Some(error) = &outcome.error {
            if !output.is_empty() && !output.ends_with('\n') {
                output.push('\n');
            }
            output.push_str(error);
        }
        let result = BashResult {
            output,
            exit_code: outcome.exit_code,
            cancelled: outcome.cancelled,
            truncated: false,
            full_output_path: None,
            full_output_error: None,
        };
        self.record_bash_result_at_generation(command, &result, exclude_from_context, generation)
            .await;
        result
    }

    /// The system prompt plus the declared tool list for export metadata
    /// (upstream `createShareTrailingEntries` /
    /// `collectBugReportMetadata`'s tool entries: name, description, JSON
    /// schema). Public for the TUI `/share` and `/bug` flows.
    pub fn share_metadata(&self) -> ShareMetadata {
        let system_prompt = self.system_prompt_snapshot();
        let tools = self
            .tools
            .iter()
            .map(|tool| {
                (
                    tool.name().to_string(),
                    tool.description().to_string(),
                    tool.parameters(),
                )
            })
            .collect();
        (system_prompt, tools)
    }
}
