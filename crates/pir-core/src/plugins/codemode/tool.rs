use super::*;

/// The `codemode` tool (upstream `codemodeSchema` + the `tools` binding list).
pub struct CodemodeTool {
    /// The settings snapshot resolved ONCE by [`CodemodePlugin`] (construction
    /// or `/reload`) and handed over at registration. [`Self::run`] reads it
    /// directly, so a script execution performs no settings IO.
    pub(super) config: CodemodeConfig,
    /// Whether the current loadout declared this tool. Upstream executes a
    /// model call only against the declared (active) tool set; pir's merged
    /// registry keeps inactive tools executable so `codemode`/`deferred`
    /// tools stay reachable from scripts, which means an inactive
    /// `model-only` tool has to refuse its own direct call. The flag is set by
    /// [`Self::prepare_loadout`], which the loadout builder calls exactly for
    /// the tools it declares (active set, not hidden), and is shared by the
    /// tool object registered for one plugin/session.
    pub(super) active: Arc<std::sync::atomic::AtomicBool>,
}

impl Default for CodemodeTool {
    fn default() -> Self {
        // Directly constructed tools (unit tests, embedders that run the tool
        // outside a session loadout) are not gated; the plugin-created tool
        // starts inactive and the loadout activates it.
        Self {
            config: CodemodeConfig::default(),
            active: Arc::new(std::sync::atomic::AtomicBool::new(true)),
        }
    }
}

impl CodemodeTool {
    /// Build the plugin's tool: inactive until a loadout declares it, with the
    /// config snapshot [`CodemodePlugin::register`] resolved.
    pub(super) fn registered(
        config: CodemodeConfig,
        active: Arc<std::sync::atomic::AtomicBool>,
    ) -> Self {
        Self { config, active }
    }

    /// Whether the most recent loadout declared this tool.
    pub(super) fn is_active(&self) -> bool {
        self.active.load(std::sync::atomic::Ordering::SeqCst)
    }
}

impl AgentTool for CodemodeTool {
    fn name(&self) -> &'static str {
        "codemode"
    }

    fn description(&self) -> &'static str {
        "Run JavaScript that calls other tools. The input is raw JavaScript (not JSON, no code fence), run as an async function body in a sandbox: top-level `await` and `return` work. No Node, file system, network, or timers.\n- `await tools.<name>({ ...args })` resolves to a tool's text output (or its structured output when it declares a schema) and rejects with an Error on failure. Nested calls run through the agent's tool pipeline (validation, hooks, permission checks).\n- `text(value)`, `console.log(...)`, and top-level `return` add output; `exit()` ends the script.\n- Optional `tools` argument: an array of tool names the script may call. Calls still running when the script ends are cancelled. Only the script's output reaches the model; nested results do not."
    }

    fn parameters(&self) -> Option<JsonValue> {
        Some(serde_json::json!({
            "type": "object",
            "properties": {
                "code": {
                    "type": "string",
                    "description": "Raw JavaScript source.",
                },
                "tools": {
                    "type": "array",
                    "items": { "type": "string" },
                    "description": "Optional allowlist of tool names the script may call. Omit to allow every registered tool except codemode itself.",
                },
            },
            "required": ["code"],
        }))
    }

    fn execution_mode(&self) -> crate::agent::tool_batch::ToolExecutionMode {
        // Scripts compose arbitrary tools; run exclusively like upstream's
        // exclusive nested-call queue.
        crate::agent::tool_batch::ToolExecutionMode::Sequential
    }

    fn exposure(&self) -> ToolExposure {
        // Upstream `tool.js:253`: `exposure: "model-only"`.
        ToolExposure::ModelOnly
    }

    fn default_active(&self) -> bool {
        // Upstream `index.js:27`: registered inactive; `--tools codemode` /
        // `defaultTools` / `setActiveTools` activate it explicitly.
        false
    }

    fn reaches_tools(&self, input: &JsonValue) -> Option<ToolReach> {
        // Upstream `reachesTools: (input) => getScriptReach(input.code)`:
        // owners that register tools late (MCP servers still connecting) wait
        // for the ones a script may reach before it runs.
        Some(script_reach(input.get("code").unwrap_or(&JsonValue::Null)))
    }

    fn prepare_loadout(&self, loadout: &ToolLoadout) -> Option<ToolLoadoutChanges> {
        // The activation signal `run` gates on. M10: it is DERIVED from the
        // current loadout, not latched. `prepare_loadout` is invoked for every
        // declared tool, so an earlier `true` stored without a paired reset
        // made `codemode` believe it was still exposed after the model stopped
        // declaring it (a mode/`--tools` change), and `run` then executed a
        // tool the session had removed. Re-derive on every build instead.
        self.active.store(
            loadout
                .declared
                .iter()
                .any(|tool| tool.name() == self.name()),
            std::sync::atomic::Ordering::SeqCst,
        );
        if self.config.mode != crate::config::settings::CodemodeMode::Only {
            return None;
        }
        // Upstream `prepareCodemodeLoadout` (mode `"only"`): requests leave
        // out the declarations of active direct tools — they stay active and
        // callable from scripts. (The mode-`"on"` description rewrite is a
        // documented deviation; see the module doc.)
        let hidden = loadout
            .declared
            .iter()
            .filter(|tool| tool.name() != self.name())
            .filter(|tool| loadout.get_exposure(tool.name()) == ToolExposure::Direct)
            .filter(|tool| {
                loadout
                    .callable
                    .iter()
                    .any(|callable| callable.name() == tool.name())
            })
            .map(|tool| tool.name().to_owned())
            .collect::<Vec<_>>();
        if hidden.is_empty() {
            None
        } else {
            Some(ToolLoadoutChanges {
                descriptions: Default::default(),
                hidden_declarations: hidden,
            })
        }
    }

    fn run(&self, args: &JsonValue, ctx: &ToolContext) -> BoxFuture<'static, ToolResult> {
        let args = args.clone();
        let mut ctx = ctx.clone();
        // Move the executor out of the cloned context: it is already shared
        // behind an `Arc` (the sandbox routing clones that `Arc` per script
        // call — a refcount bump), so the `take` is a move and the second
        // full executor clone `ctx.nested.clone()` would cost never happens.
        // `execute` reads the executor from its own parameter, never the (now
        // empty) context field.
        let nested = ctx.nested.take();
        let config = self.config;
        let active = self.is_active();
        Box::pin(async move { execute(&args, &ctx, nested, config, active).await })
    }
}

/// Tool execution entry point (upstream `executeCodemode`, reduced).
///
/// `nested` is the calling context's nested-call executor, already owned by
/// the caller (`CodemodeTool::run` takes it out of its cloned context) so the
/// script's session routing can hold the shared `Arc`. `config` is the
/// plugin's cached settings snapshot (never a disk read here); `active` is
/// whether the current loadout declared the tool.
pub(super) async fn execute(
    args: &JsonValue,
    ctx: &ToolContext,
    nested: Option<Arc<NestedToolExecutor>>,
    config: CodemodeConfig,
    active: bool,
) -> ToolResult {
    // Upstream executes a model tool call against the declared tool set only;
    // an inactive `model-only` tool is unknown to it. The merged pir registry
    // keeps inactive tools executable, so the tool refuses its own direct
    // call here (the same error the scheduler returns for an unknown name).
    if !active {
        return ToolResult::error(format!("Tool {CODEMODE_TOOL_NAME} not found"));
    }
    #[derive(serde::Deserialize)]
    #[serde(rename_all = "camelCase")]
    struct Params {
        code: String,
        #[serde(default)]
        tools: Option<Vec<String>>,
    }
    // Deserialize straight from the borrowed `Value` (`&Value` implements
    // `serde::Deserializer`): the old `from_value(args.clone())` copied the
    // whole arguments object — including the `code` script, the largest
    // string a codemode call carries — only to parse it.
    let params: Params = match <Params as serde::Deserialize>::deserialize(args) {
        Ok(params) => params,
        Err(error) => return ToolResult::error(format!("Invalid codemode parameters: {error}")),
    };

    let started = Instant::now();
    // Split the optional `// @options:` preamble (upstream
    // `parseCodemodeSource`; a failure fails the tool with the upstream
    // `CodemodeSourceError` text).
    let (code, source_options) = match parse_codemode_source(&params.code) {
        Ok(parsed) => parsed,
        Err(error) => return ToolResult::error(error),
    };

    let Some(executor) = nested else {
        return ToolResult::error(
            "codemode requires a running tool-call context with nested tool execution",
        );
    };
    if ctx.is_aborted() {
        return ToolResult::error("Request was aborted before the script could run");
    }

    let inline_budget = source_options
        .max_output_tokens
        .map(|tokens| tokens.min(u32::MAX as u64) as u32)
        .unwrap_or(config.inline_budget);
    let timeout_override = source_options.timeout_ms.map(Duration::from_millis);
    let limits =
        SandboxLimits::resolve(inline_budget, timeout_override, config.sandbox_memory_bytes);
    let outcome = run_sandbox(
        &code,
        params.tools.as_deref(),
        ScriptRouting::Session(executor),
        ctx.signal.clone(),
        limits,
    )
    .await;

    // Upstream result header (execute.ts): the completed/failed line, the
    // wall time, then the output items.
    let header = format!(
        "Script {}\nWall time {:.1} seconds\nOutput:",
        if outcome.ok { "completed" } else { "failed" },
        started.elapsed().as_secs_f32()
    );
    let mut content = if outcome.output.is_empty() {
        header
    } else {
        format!("{header}\n{}", outcome.output)
    };
    if !outcome.ok {
        if !content.ends_with('\n') {
            content.push('\n');
        }
        content.push_str("Script error:\n");
        content.push_str(
            &outcome
                .error_head
                .unwrap_or_else(|| "Error: unknown script error".to_owned()),
        );
    }
    if outcome.ok {
        ToolResult::ok(content)
    } else {
        ToolResult::error(content)
    }
}
