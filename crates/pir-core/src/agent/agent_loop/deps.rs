use super::*;

/// Dependencies for a single agent run.
pub struct LoopDeps {
    /// Streams assistant messages from the model.
    pub stream: StreamFn,
    /// Registered tools.
    pub tools: Arc<ToolRegistry>,
    /// Tool execution scheduler and its configuration.
    pub scheduler: ToolScheduler,
    /// Optional tool lifecycle hooks (`beforeToolCall` / `afterToolCall`).
    ///
    /// `Arc` so a session can install one hook handle for every run it drives:
    /// the run hands the same handle to the scheduler (which also gives it to
    /// detached background calls, so the after-hook still applies to their
    /// real results) and to the nested `ctx.executeTool` executor.
    ///
    /// Timing is the scheduler's (upstream `agent-loop.ts:738-766,880-912`):
    /// the extension/plugin `tool_call` face runs after validation and before
    /// the before-hook, the before-hook runs before execution, the after-hook
    /// runs after the tool and before the extension/plugin `tool_result` face,
    /// and both faces stay exactly-once — installing hooks never re-dispatches
    /// an extension event.
    pub hooks: Option<Arc<ToolHooks>>,
    /// Optional JS extension runtime. When set, the scheduler dispatches
    /// `tool_call` (after validation, before execution) and `tool_result`
    /// (after the tool/after-hook, before that call's `tool_execution_end`)
    /// through it.
    pub extensions: Option<crate::extensions::ExtensionHandle>,
    /// Unified plugin host for the NATIVE (Rust) event fan-out.
    ///
    /// `extensions` stays the JS dispatch face; this host delivers the same
    /// loop events to the non-JS plugins exactly once (the host's JS adapter
    /// is skipped, so a session with a JS runtime does not dispatch twice).
    /// The session installs its own host here; a builtin-only plan (plan-only
    /// handle, no JS runtime) is the case that motivates the seam: `phone`'s
    /// `on_event` and any inline Rust plugin observe `agent_start`,
    /// `message_*`, `tool_execution_*`, and `agent_end` without one JS
    /// handler. `None` (print mode, bare embedders) leaves dispatch unchanged.
    pub plugin_events: Option<Arc<crate::plugins::PluginHost>>,
    /// MCP reach readiness hook: when set, every tool batch awaits the MCP
    /// servers its calls may reach before the scheduler executes it (upstream
    /// the `mcp` extension's `tool_call` handler). The session builds it from
    /// the unified plugin host ([`crate::agent_session`]); a host without one
    /// (print mode) leaves it `None`.
    pub tool_call_wait: Option<ToolCallWaitFn>,
    /// Assistant `message_end` repair hook (the `tool-repair` builtin's seam,
    /// scope doc §2): when set, the finalized assistant message passes through
    /// the hook BEFORE the terminal assignment, context push, persistence, and
    /// tool-call extraction — so a committed repair is what the transcript
    /// records and what `validate_arguments` sees at batch preflight. `None`
    /// (every host that does not build the hook) changes nothing.
    pub message_end_repair: Option<MessageEndRepairFn>,
    /// Runtime model handed to the `prepare_request` hook (upstream
    /// `config.model`); `None` for model-less embedders.
    pub model: Option<Model>,
    /// Runtime thinking level handed to the `prepare_request` hook and
    /// recorded on every assistant message (upstream `config.reasoning`).
    pub thinking_level: ThinkingLevel,
    /// Called after each completed turn, before `turn_end`; `End` stops the
    /// loop, `Continue` guarantees one more provider request.
    pub finish_turn: Option<FinishTurnHook>,
    /// Called before every conversational provider request; may replace the
    /// context, model, and thinking level.
    pub prepare_request: Option<PrepareRequestHook>,
    /// Called when a turn has no more tool calls; returns follow-up prompts.
    /// Ordinary user follow-ups are drained only at the END of the inner tool
    /// loop (upstream `getFollowUpMessages` after `hasMoreToolCalls` turns
    /// false), never between tool batches.
    pub follow_up: Option<FollowUpFn>,
    /// Called at every completed tool batch; returns detached background tool
    /// results to inject into a model that keeps calling tools (A6). Kept
    /// separate from [`Self::follow_up`] so a queued user message cannot
    /// hijack the middle of a tool batch.
    pub background_follow_up: Option<FollowUpFn>,
    /// Working directory supplied to every tool invocation.
    pub cwd: std::path::PathBuf,
    /// Maximum number of turns before the loop gives up. The default is
    /// UNBOUNDED (upstream's loop has no turn cap); hosts that want a cap set
    /// it explicitly. Reaching the cap ends the run with a synthesized
    /// `StopReason::Error` terminal (see [`TURN_CAP_ERROR_PREFIX`]), never a
    /// silent break: a truncated run must not look like a finished one.
    pub max_turns: usize,
    /// Efficient profile: cap the model-visible text of one tool result. `0`
    /// keeps the historical unlimited behavior. The full text remains in the
    /// tool result details/UI payload; only the provider-visible text is
    /// shortened.
    pub tool_result_max_bytes: usize,
    /// Efficient profile: inject a convergence nudge after this many turns
    /// (0 = disabled). The run is not terminated by the soft budget.
    pub soft_turn_budget: usize,
    /// Efficient profile: stop the run once cumulative provider input tokens
    /// cross this budget (0 = disabled).
    pub max_total_tokens: u64,
    /// Agent-level turn retry policy (upstream `AgentSession._prepareRetry`):
    /// a turn that ends with a retryable provider error is re-issued with
    /// exponential backoff instead of ending the run.
    ///
    /// The default is the upstream settings default (3 retries, 2 s base,
    /// 60 s cap — `SettingsManager::retry_settings`); `None` disables
    /// agent-level retries for this run. Hosts that resolve `settings.retry`
    /// themselves should install
    /// `SettingsManager::agent_retry_policy()` here. This budget is separate
    /// from the transport's own pre-first-byte retry
    /// (`StreamOptions::max_retries`): the loop re-issues the whole turn once
    /// per attempt, and never re-issues a status failure the transport
    /// already exhausted (see [`retryable_turn_error`]).
    pub retry: Option<pir_ai_types::util::AgentRetryPolicy>,
    /// Observer for the agent-level retry lifecycle (upstream
    /// `auto_retry_start` / `auto_retry_end`). The loop is the only writer: a
    /// scheduled retry reports `Start` before its backoff, and the lifecycle
    /// closes with exactly one `End` (success, exhausted/failed, or
    /// `"Retry cancelled"`). The transport's own retry budget does not use
    /// this sink, so the two retry layers never double-report.
    pub retry_events: Option<AgentRetryEventSink>,
    /// Host cancel handle for the agent-layer retry wait ([`RetryWaitAbort`]):
    /// the session arms it per backoff so `abort_retry()` (Esc during the
    /// countdown) stops the wait immediately (PIR-BIN-100). `None` leaves the
    /// wait cancellable only by the run's own abort signal.
    pub retry_wait_abort: Option<std::sync::Arc<dyn RetryWaitAbort>>,
    /// Host-provided session environment for tools that spawn agent runs (the
    /// `subagent` builtin; upstream `ctx.model`/`ctx.hasUI`).
    pub session_env: Option<Arc<crate::agent::tool_execution::ToolSessionEnv>>,
    /// Live tool partial-result channel for hosts that do NOT build a
    /// [`crate::agent::tool_execution::ToolSessionEnv`] (print mode): the loop
    /// hands it to every tool context as `on_update`, the transport of the
    /// extension `tool_execution_update` event (upstream
    /// `emitToolExecutionUpdate`, agent-loop.ts:779-788). Takes precedence
    /// over `session_env.on_update` when a host sets both.
    pub tool_updates: Option<crate::agent::tool_execution::ToolUpdateFn>,
    /// Names tools may call through `ctx.executeTool()` (upstream
    /// `_getCallableTools`): active `direct` tools plus registered
    /// `codemode`/`deferred` tools. `None` keeps the registry-wide default
    /// (every registered tool is callable), which is also what `model-only`
    /// exposure needs to forbid — a set without the name refuses nested calls.
    pub nested_callable: Option<Arc<std::collections::BTreeSet<String>>>,
    /// Per-runtime placeholder-commit and tool-batch boundary tracker for
    /// detached (`background: true`) tool calls
    /// ([`crate::agent::commit::CommitTracker`]).
    ///
    /// One tracker belongs to the host's background registry (`AgentSession`,
    /// the print host). The loop holds its batch barrier from the assistant
    /// message that carries a tool batch through the batch's last
    /// `tool_result` write, so a background completion can never persist
    /// between a tool call and its result. `None` (a host with no background
    /// calls) skips the barrier entirely.
    pub commit_tracker: Option<Arc<crate::agent::commit::CommitTracker>>,
}
