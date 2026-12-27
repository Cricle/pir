use super::*;

/// Execute a leading `/name args` prompt as a NATIVE (Rust backend) plugin
/// command (`/todos`, `/mcp`, ...), the print twin of the TUI worker's
/// native-command route. The command lives in the plugin host's unified
/// registry; it is NOT in the JS runtime's `command_defs()`, so without this
/// branch a builtin command is sent to the model as a prompt.
///
/// Only a `CommandBackend::Rust` registration is claimed here; JS commands
/// keep the existing runtime dispatch
/// ([`try_extension_command_with_events`]) so their legacy registration and
/// reload behavior is unchanged. The outcome's `error` field carries the
/// command's display text even on success (the `/todos` list), so it is
/// reported on stderr as `[ext] command:<name>: <text>` for both faces —
/// the same mapping the TUI worker uses. The turn is consumed either way.
pub(super) async fn try_native_plugin_command(
    plugins: &crate::plugins::PluginHost,
    prompt: &str,
    session: &SharedSession,
    session_dir: &std::path::Path,
    navigate_summary: Option<&crate::agent_session::NavigateSummaryBinding>,
    session_events: Option<PrintSessionEventSink>,
    agent_retry: Option<pir_ai_types::util::AgentRetryPolicy>,
) -> bool {
    if !prompt.starts_with('/') {
        return false;
    }
    let (name, args) = match prompt.find(' ') {
        Some(index) => (&prompt[1..index], &prompt[index + 1..]),
        None => (&prompt[1..], ""),
    };
    if name.is_empty() {
        return false;
    }
    let Some(command) = plugins.registry().find_command(name) else {
        return false;
    };
    if !matches!(
        command.backend.as_ref(),
        Some(crate::plugins::CommandBackend::Rust(_))
    ) {
        return false;
    }
    match plugins.dispatch_command(name, args).await {
        Ok(outcome) => {
            if let Some(text) = outcome.error {
                if !text.is_empty() {
                    eprintln!("[ext] command:{name}: {text}");
                }
            }
        }
        Err(error) => eprintln!("[ext] command:{name}: {error}"),
    }
    apply_print_command_actions(
        name,
        session,
        session_dir,
        navigate_summary,
        session_events,
        agent_retry,
    )
    .await;
    true
}

/// Execute a leading `/name args` prompt as an extension command (upstream
/// `AgentSession.prompt` → `_tryExecuteExtensionCommand`, whose command
/// context carries the `commandContextActions` surface): the first registered
/// command wins and the handler runs over the extension actor's RPC mailbox
/// (`dispatch_command`). A registered `reload` command dispatches the
/// runtime's reload action. Session-control actions the handler requested
/// through the command ctx (`ctx.newSession` / `ctx.fork` /
/// `ctx.navigateTree` / `ctx.switchSession` / `ctx.reload` — upstream
/// print-mode.ts:78-100 `commandContextActions`) are drained from the
/// crate-level action queue and applied against this host's shared session
/// storage after the handler settles; application failures surface on stderr
/// like upstream `emitError`, and the turn is consumed either way, like
/// upstream's "handled". `false` means no extension command matched and the
/// prompt falls through to the model.
pub async fn try_extension_command(
    runtime: &crate::extensions::ExtensionHandle,
    prompt: &str,
    session: &SharedSession,
    session_dir: &std::path::Path,
    navigate_summary: Option<&crate::agent_session::NavigateSummaryBinding>,
) -> bool {
    try_extension_command_impl(
        runtime,
        prompt,
        session,
        session_dir,
        navigate_summary,
        None,
        None,
    )
    .await
}

/// [`try_extension_command`] with the host's out-of-loop session-event sink.
///
/// `run_print` installs it in JSON mode so a `navigateTree({summarize})`
/// branch summary's own retry lifecycle (upstream
/// `summarization_retry_scheduled` / `summarization_retry_attempt_start` /
/// `summarization_retry_finished`) reaches the `--mode json` stream. Text mode
/// passes `None` and emits nothing, exactly like every other print session
/// event. The run's agent retry policy governs the branch summarizer in both
/// modes.
pub(super) async fn try_extension_command_with_events(
    runtime: &crate::extensions::ExtensionHandle,
    prompt: &str,
    session: &SharedSession,
    session_dir: &std::path::Path,
    navigate_summary: Option<&crate::agent_session::NavigateSummaryBinding>,
    session_events: Option<PrintSessionEventSink>,
    agent_retry: Option<pir_ai_types::util::AgentRetryPolicy>,
) -> bool {
    try_extension_command_impl(
        runtime,
        prompt,
        session,
        session_dir,
        navigate_summary,
        session_events,
        agent_retry,
    )
    .await
}

pub(super) async fn try_extension_command_impl(
    runtime: &crate::extensions::ExtensionHandle,
    prompt: &str,
    session: &SharedSession,
    session_dir: &std::path::Path,
    navigate_summary: Option<&crate::agent_session::NavigateSummaryBinding>,
    session_events: Option<PrintSessionEventSink>,
    agent_retry: Option<pir_ai_types::util::AgentRetryPolicy>,
) -> bool {
    if !prompt.starts_with('/') {
        return false;
    }
    let (name, args) = match prompt.find(' ') {
        Some(index) => (&prompt[1..index], &prompt[index + 1..]),
        None => (&prompt[1..], ""),
    };
    if name.is_empty() {
        return false;
    }
    if !runtime
        .command_defs()
        .iter()
        .any(|command| command.name == name)
    {
        return false;
    }
    match runtime.dispatch_command(name, args).await {
        Ok(outcome) => {
            if let Some(error) = outcome.error {
                eprintln!("[ext] command:{name}: {error}");
            }
        }
        Err(error) => eprintln!("[ext] command:{name}: {error}"),
    }
    apply_print_command_actions(
        name,
        session,
        session_dir,
        navigate_summary,
        session_events,
        agent_retry,
    )
    .await;
    true
}

/// The print host's summarizer-retry observer: maps the compaction module's
/// retry transitions onto the upstream `summarization_retry_*` session events
/// for `source` and writes them through `sink`.
///
/// One mapping serves both out-of-loop summarizer paths — the extension
/// command context's `navigateTree({summarize})` (source `branchSummary`) and
/// the threshold compaction summarizer (source `compaction`, reason
/// `threshold`) — so the wire shapes cannot drift apart. Public for tests/.
pub fn print_summarization_retry_observer(
    sink: PrintSessionEventSink,
    source: crate::agent_session::SummarizationRetrySource,
) -> compaction::SummarizationRetryObserver {
    Arc::new(move |event| {
        let session_event = match event {
            compaction::SummarizationRetryEvent::Scheduled {
                attempt,
                max_attempts,
                delay_ms,
                error_message,
            } => SessionEvent::SummarizationRetryScheduled {
                attempt,
                max_attempts,
                delay_ms,
                error_message,
            },
            compaction::SummarizationRetryEvent::AttemptStart => {
                SessionEvent::SummarizationRetryAttemptStart { source }
            }
            compaction::SummarizationRetryEvent::Finished => {
                SessionEvent::SummarizationRetryFinished
            }
        };
        sink(&session_event);
    })
}

/// Run one threshold-compaction summarizer pipeline with that run's retry
/// observer installed (upstream `_runAutoCompaction("threshold")` wraps its
/// summarizer in `_summarizationRetryCallbacks({source: "compaction",
/// reason: "threshold"})`).
///
/// The observer is the compaction module's task-local seam
/// ([`compaction::with_summarization_retry`]), so every nested summarizer call
/// of the run (history + split-turn prefix + chunk folds) reports its single
/// dropped-stream retry as `summarization_retry_scheduled` /
/// `summarization_retry_attempt_start` (source `compaction`, reason
/// `threshold`) / `summarization_retry_finished` through the host's
/// out-of-loop sink. Text mode (`None`) runs the future untouched and emits
/// nothing, like every other print session event.
pub(super) async fn with_threshold_compaction_retry_events<F, T>(
    session_events: &Option<PrintSessionEventSink>,
    policy: Option<pir_ai_types::util::AgentRetryPolicy>,
    signal: Option<pir_ai_types::AbortSignal>,
    future: F,
) -> T
where
    F: std::future::Future<Output = T>,
{
    let observer: compaction::SummarizationRetryObserver = match session_events {
        Some(sink) => print_summarization_retry_observer(
            Arc::clone(sink),
            crate::agent_session::SummarizationRetrySource::Compaction {
                reason: "threshold",
            },
        ),
        // Text mode emits no session events, but the run's retry policy still
        // governs the summarizer's attempts.
        None => Arc::new(|_event| {}),
    };
    compaction::with_summarization_retry_policy(observer, policy, signal, future).await
}

/// Run the branch summarizer with the summarizer-retry observer installed and
/// its lifecycle frames written to `sink`.
///
/// The storage-level [`crate::agent_session::generate_navigation_summary`]
/// accepts no observer (it is shared with hosts that build their own event
/// channel), so the print host installs the compaction module's public
/// task-local observer around the call itself — the same seam the session
/// wraps its navigate summary in (`compaction::with_summarization_retry`).
/// The summarizer's dropped-stream retry then reports upstream
/// `summarization_retry_scheduled` / `summarization_retry_attempt_start`
/// (source `branchSummary`) / `summarization_retry_finished` through the
/// host's out-of-loop sink. Public for tests/.
pub async fn generate_navigation_summary_with_retry_events(
    plan: &crate::agent_session::PreparedNavigateTree,
    binding: &crate::agent_session::NavigateSummaryBinding,
    sink: Option<PrintSessionEventSink>,
    policy: Option<pir_ai_types::util::AgentRetryPolicy>,
) -> Result<crate::agent_session::NavigateSummaryOutcome, String> {
    let observer: compaction::SummarizationRetryObserver = match sink {
        Some(sink) => print_summarization_retry_observer(
            sink,
            crate::agent_session::SummarizationRetrySource::BranchSummary,
        ),
        // Text mode has no event sink; the retry policy still applies.
        None => Arc::new(|_event| {}),
    };
    compaction::with_summarization_retry_policy(
        observer,
        policy,
        None,
        crate::agent_session::generate_navigation_summary(plan, binding),
    )
    .await
}
