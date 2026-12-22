use super::*;

pub(crate) async fn run_prompt(
    run: WorkerRun,
    services: RunServices<'_>,
    commands: &mut tokio::sync::mpsc::Receiver<WorkerCommand>,
    queued_prompts: &mut std::collections::VecDeque<String>,
) {
    let RunServices {
        session,
        events,
        streaming,
        session_dir,
        debug_mode,
        pulse,
    } = services;
    // COMPACT-INPUT §5: a compaction started outside this command loop
    // (extension `ctx.compact`, or a threshold run that outlived its prompt)
    // still owns the transcript. `session.prompt` rejects a COMPACTING claim
    // synchronously, and an entry appended mid-compaction can fall outside
    // its cut point — hold the submitted prompt until the claim releases so
    // the TUI's queued message starts exactly once, after it is safe.
    if session.is_compacting() {
        session.wait_until_idle().await;
    }
    let _ = events.send(WorkerEvent::Working(Some("Working".to_string())));
    streaming.store(true, Ordering::SeqCst);
    // F12: `AgentEnd` (RunSettled) can be followed by an Err return from
    // `session.prompt` — e.g. a failure while finalizing the run. The UI
    // already settled its OSC 7501 reporter, and a second settle (RunFailed)
    // would corrupt the status transitions. Handler and run_prompt share a
    // per-run flag; RunFailed is only emitted when the run never settled.
    let run_settled = Arc::new(AtomicBool::new(false));
    // `bg: N` source: the session's registry snapshot. The run's event handler
    // refreshes it on every tool lifecycle edge; the completion subscription
    // (`on_session_event`) refreshes it after each background completion, which
    // can land long after the run settled.
    let background_count: Arc<dyn Fn() -> usize + Send + Sync> = {
        let session = Arc::clone(session);
        Arc::new(move || session.background_calls().len())
    };
    let handler = worker_event_handler(
        events.clone(),
        Arc::clone(&run_settled),
        background_count,
        Arc::clone(pulse),
    );
    let prompt_session = Arc::clone(session);
    // PIR-TUI-019 allocator high-water: env-gated (`PIR_ALLOC_TRACE`), one
    // sample per prompt run. Disabled builds pay two relaxed loads per
    // allocation in the delegating global allocator.
    let alloc_before = if crate::alloc_trace::enabled() {
        crate::alloc_trace::reset_peak();
        Some(crate::alloc_trace::snapshot())
    } else {
        None
    };
    let mut prompt_task = tokio::spawn(async move {
        match run {
            // TUI input is upstream `InputSource::Interactive`; a handler's
            // `handled` outcome swallows the prompt without starting a turn.
            WorkerRun::Prompt(text) => {
                prompt_session
                    .prompt_with_source_owned(text, "interactive", handler)
                    .await
            }
            // A custom-message run goes through the same setup as a prompt
            // (compaction check, `before_agent_start` with
            // `messageType: "custom"`, tool loadout, system patch). An idle
            // `pi.sendUserMessage()` rides this pump as a reserved user-run
            // record and reports `source: "extension"` to `input` handlers.
            WorkerRun::Custom(message) => {
                prompt_session
                    .run_custom_turn_with_source(message, "extension", handler)
                    .await
            }
        }
    });
    let mut result = None;
    // A session-switching command that arrives mid-run settles the active
    // turn FIRST (upstream `teardownCurrent`: `await session.abort()` before
    // newSession/switchSession/fork swap the session manager,
    // agent-session-runtime.ts:151-161,226-260; `/new` runs it even while
    // streaming, interactive-mode.ts:3306/6926-6934). The outgoing session
    // keeps its settled turn and the replacement never receives a steer /
    // tail meant for the old run.
    let mut switch_command: Option<WorkerCommand> = None;
    // Set when the command channel closes (the UI exited mid-run): the open
    // prompt task gets aborted so it cannot keep writing to the session
    // while `worker_loop` tears it down (`session.shutdown()`).
    let mut ui_exited = false;
    loop {
        tokio::select! {
            done = &mut prompt_task => {
                result = Some(done);
                break;
            }
            incoming = commands.recv() => {
                match incoming {
                    Some(WorkerCommand::Prompt(queued)) => queued_prompts.push_back(queued),
                    Some(
                        command @ (WorkerCommand::NewSession { .. }
                        | WorkerCommand::ForkSession { .. }
                        | WorkerCommand::OpenSession { .. }
                        | WorkerCommand::OpenSessionPath { .. }
                        // The remaining storage swaps are deferred too: the
                        // UI already reset its transcript and armed the
                        // switch gate, so the outgoing run must settle (and
                        // its events drain) before the new transcript owns
                        // the channel.
                        | WorkerCommand::Import { .. }
                        | WorkerCommand::ForkFromEntry { .. }
                        | WorkerCommand::NavigateTree { .. }
                        | WorkerCommand::NavigateTreeWithSummary { .. }),
                    ) => {
                        session.abort();
                        switch_command = Some(command);
                    }
                    Some(other) => {
                        handle_session_command(other, session, events, session_dir, debug_mode)
                            .await;
                        // Mid-run command boundary: plugin commands (phone
                        // start/stop, todos, ...) change status while the
                        // turn streams.
                        pulse.signal();
                    }
                    None => {
                        // Exit race: without the abort the detached prompt
                        // task keeps streaming into the session while
                        // `shutdown()` runs (truncated/interleaved session
                        // records, extension teardown racing live tool
                        // calls).
                        ui_exited = true;
                        prompt_task.abort();
                        break;
                    }
                }
            }
        }
    }
    if ui_exited {
        // Wait for the cancellation to land (the task is dropped at its
        // next poll) so nothing touches the session past this point.
        let _ = prompt_task.await;
    }
    if let Some(before) = alloc_before {
        let after = crate::alloc_trace::snapshot();
        crate::alloc_trace::write_sample("prompt", before, after);
    }
    streaming.store(false, Ordering::SeqCst);
    let outcome = match result {
        Some(Ok(inner)) => inner,
        Some(Err(join_error)) => Err(anyhow::anyhow!("prompt task failed: {join_error}")),
        None => Err(anyhow::anyhow!("prompt channel closed mid-run")),
    };
    match outcome {
        Ok(_) => {
            // Report the post-turn context usage for the footer.
            if let Some(usage) = session.context_usage().await {
                let _ = events.send(WorkerEvent::Usage {
                    context_percent: usage.percent,
                    context_window: usage.context_window,
                });
            }
            let _ = events.send(WorkerEvent::Idle);
        }
        Err(error) => {
            let message = format!("prompt failed: {error}");
            // F12: only report the failure outcome when the run has not
            // already settled (AgentEnd → RunSettled); a double settle
            // would re-run the reporter's end transitions.
            if !run_settled.load(Ordering::SeqCst) {
                // OSC 7501: the run died before the agent loop could report
                // its end — surface it as an error outcome (upstream
                // message_end stopReason=error behavior).
                let _ = events.send(WorkerEvent::RunFailed {
                    error: message.clone(),
                });
            }
            let _ = events.send(WorkerEvent::Error(message.clone()));
            // A dead prompt task never emits a run end: fill every
            // still-pending tool block with the failure (upstream error
            // message_end behavior).
            let _ = events.send(WorkerEvent::ToolCallsAborted { message });
            let _ = events.send(WorkerEvent::Idle);
        }
    }
    // The run has settled (its messages are persisted to the outgoing
    // session): apply the deferred session switch now — upstream
    // `teardownCurrent` awaits the abort BEFORE swapping the manager
    // (agent-session-runtime.ts:151-161), so `/new` mid-stream can never
    // steer the next message into a run that no longer owns the storage.
    // A UI exit (Ctrl+D mid-run: `ui_exited`) DISCARDS the deferred switch
    // instead: the process is tearing the session down, a swapped manager
    // would never be observed, and the switch could still spawn storage
    // work racing `session.shutdown()`.
    if !ui_exited {
        // `/debug enable`: append this run's timing block as one transcript
        // notice. The run has settled (its summary was stored by the session
        // before the prompt future resolved) — this rides the existing settle
        // seam and never interleaves with live streaming. A UI exit discards
        // it: the events channel has no consumer left.
        report_run_diagnostics(events, debug_mode, session);
        if let Some(command) = switch_command {
            handle_session_command(command, session, events, session_dir, debug_mode).await;
        }
    }
    // A settled run is a status boundary (plugins tracking turns/todos flip
    // their status on agent_end/TurnEnd). The run event handler signals on
    // those events; this covers the session-finalization tail and a deferred
    // session switch. An unchanged snapshot stays unpublished.
    pulse.signal();
}

/// Idle-drain pump shared by the per-command housekeeping and the one-time
/// startup pump (PIR-TUI-043): apply the actionable notifications extensions
/// queued outside a run — upstream applies an extension's side effects as its
/// call happens — and start a run for EVERY custom run they queued (idle
/// `pi.sendMessage(..., {triggerTurn: true})` / `pi.sendUserMessage(...)`;
/// upstream starts that run immediately instead of waiting for the next
/// prompt). `take_pending_custom_run` pops each record, so a queued run
/// executes exactly once no matter which caller reaches it.
pub(crate) async fn pump_pending_custom_runs(
    services: RunServices<'_>,
    commands: &mut tokio::sync::mpsc::Receiver<WorkerCommand>,
    queued_prompts: &mut std::collections::VecDeque<String>,
) {
    let RunServices {
        session,
        events,
        streaming,
        session_dir,
        debug_mode,
        pulse,
    } = services;
    session.apply_pending_extension_notifications().await;
    // Extension side effects applied between runs can flip a plugin status
    // too (custom messages, queued UI actions).
    pulse.signal();
    while let Some(message) = session.take_pending_custom_run() {
        run_prompt(
            WorkerRun::Custom(message),
            RunServices {
                session,
                events,
                streaming,
                session_dir,
                debug_mode,
                pulse,
            },
            commands,
            queued_prompts,
        )
        .await;
    }
}

/// Complete one OPENED session attach: abort the outgoing session's
/// background work, swap the storage, replay the target's stored history,
/// announce the attached tab, and report the outcome. Shared by `/resume`
/// (the picker hands over an already-open manager) and the `/sessions` tab
/// switch (the worker opened the file for
/// [`WorkerCommand::OpenSessionPath`]).
pub(crate) async fn attach_opened_session(
    session: &std::sync::Arc<pir_core::agent_session::AgentSession>,
    events: &WorkerEventSender,
    manager: pir_core::session_manager::SessionManager,
    path: String,
    switch_epoch: u64,
) {
    // §2.5: a background call of the old session must never write into the
    // resumed transcript.
    session.abort_all_background();
    // Resolve the incoming branch's recorded model BEFORE the swap consumes
    // the manager: a resumed session continues on the model it was last
    // using (upstream `createAgentSession` on a session switch), and
    // extensions observe that as `model_select { source: "restore" }`.
    let recorded_model = manager
        .build_session_projection()
        .ok()
        .and_then(|projection| projection.model)
        .and_then(|(provider, model_id)| session.find_model(&provider, &model_id));
    match session.replace_session_storage(manager).await {
        true => {
            if let Some(model) = recorded_model {
                let _ = session.restore_model(model).await;
            }
            // The swap pushed a snapshot with the model active BEFORE the
            // restored one; refresh it (same entries, restored model) so a
            // pre-prompt `/todos`/plugin read sees the resumed session's
            // model, matching what the first prompt's push will use.
            session.push_session_context_on_attach().await;
            // The swap is done: everything emitted from here on describes the
            // ATTACHED session (the replay follows), so open the UI's gate
            // before the first replay event.
            let _ = events.send(WorkerEvent::SessionSwitchSettled { switch_epoch });
            // Replay the attached transcript before the status line
            // (upstream `handleResumeSession`: the rebind renders the
            // session state, then `showStatus("Resumed session")`,
            // interactive-mode.ts:5751-5770; the render path is
            // `renderInitialMessages`, interactive-mode.ts:4208). A
            // tail-first resume announces its paged window and hands the UI
            // the load-more cursor, exactly like startup.
            let first_user = replay_transcript_entries(session, events).await;
            announce_paged_session(session, events).await;
            announce_session_attached(session, events, Some(path.clone()), first_user.as_deref())
                .await;
            report_session_outcome(events, Ok(format!("Resumed session: {path}")));
        }
        false => {
            // A failed/refused switch also settles the epoch: the UI keeps its
            // outgoing transcript and must not stay gated.
            let _ = events.send(WorkerEvent::SessionSwitchSettled { switch_epoch });
            report_session_outcome(events, Err(NO_SESSION_STORAGE.to_string()));
        }
    }
}

impl LiveBashTail {
    #[doc(hidden)]
    pub fn new() -> Self {
        Self {
            tail: String::new(),
            last_emit: None,
        }
    }

    /// Append one decoded chunk; `Some(snapshot)` exactly when the throttle
    /// lets a new live snapshot out (the first chunk, then one per
    /// [`LIVE_BASH_UPDATE_THROTTLE`]), the rolling tail otherwise.
    #[doc(hidden)]
    pub fn push(&mut self, chunk: &str, now: std::time::Instant) -> Option<String> {
        self.tail.push_str(chunk);
        if self.tail.len() > LIVE_BASH_TAIL_BYTES.saturating_mul(2) {
            // Trim back to the keep window at a char boundary (chunks are
            // decoded text; a cut inside a character would leave a leading
            // replacement char).
            let mut cut = self.tail.len() - LIVE_BASH_TAIL_BYTES;
            while cut < self.tail.len() && !self.tail.is_char_boundary(cut) {
                cut += 1;
            }
            self.tail.drain(..cut);
        }
        if let Some(last) = self.last_emit {
            if now.duration_since(last) < LIVE_BASH_UPDATE_THROTTLE {
                return None;
            }
        }
        self.last_emit = Some(now);
        Some(self.tail.clone())
    }

    /// The retained rolling tail (test seam).
    #[doc(hidden)]
    pub fn tail(&self) -> &str {
        &self.tail
    }
}

impl UserBashStreamSink {
    /// One callback feeding this sink; `Box<dyn Fn(&str) + Send + Sync>` is
    /// the session bash executor's chunk-callback shape.
    fn callback(self: &Arc<Self>) -> Box<dyn Fn(&str) + Send + Sync> {
        let sink = Arc::clone(self);
        Box::new(move |delta: &str| sink.push(delta))
    }

    fn push(&self, chunk: &str) {
        let snapshot = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .push(chunk, std::time::Instant::now());
        let Some(output) = snapshot else {
            return;
        };
        let _ = self.events.send(WorkerEvent::ToolUpdate {
            call_id: None,
            request_id: Some(self.request_id),
            tool_name: "bash".to_string(),
            args: self.args.clone(),
            output,
            is_error: false,
            blocked: false,
            details: None,
            images: Vec::new(),
            partial: true,
        });
    }
}

/// Run one `!`/`!!` command off the worker's command loop.
///
/// The command itself goes through the session's async bash executor when no
/// `user_bash` extension takes it: that path registers an abort signal
/// (`AgentSession::abort_bash` reaches it), streams chunks into the pending
/// block through [`UserBashStreamSink`] (upstream `BashExecutionComponent`'s
/// live output), and records the `bashExecution` entry in the session
/// context/transcript. The previous local `wait_with_output` blocked the
/// current-thread worker for the whole command (no delta polling, no command
/// handling, Esc unreachable) and persisted nothing. A `user_bash` result is
/// recorded by the same `record_bash_result` contract upstream uses for both
/// execution faces.
///
/// This runs in its own task so the command loop keeps draining: an idle `!`
/// stays cancellable with Esc, and a `!` issued during a streaming run cannot
/// stall the prompt task.
pub(crate) async fn run_user_bash(
    session: std::sync::Arc<pir_core::agent_session::AgentSession>,
    events: WorkerEventSender,
    command_line: String,
    request_id: u64,
) {
    // The transcript this command belongs to. `/new`, `/resume`, a fork or an
    // import can swap the storage while the command runs; the completion then
    // must not record into (or draw a block in) the replacement session.
    let generation = session.session_storage_generation();
    let exclude_from_context = command_line.starts_with('!');
    let command = if exclude_from_context {
        &command_line[1..]
    } else {
        command_line.as_str()
    };
    let outcome = session
        .dispatch_user_bash_event(command, exclude_from_context)
        .await;
    // Live output streaming (upstream `handleBashCommand`'s `onChunk` →
    // `BashExecutionComponent.appendOutput`): both executing arms feed every
    // decoded chunk into this sink, which forwards a partial `ToolUpdate` for
    // the pending `!` block. The extension-`Handled` and failed-handler arms
    // never stream (upstream appends their whole result at once).
    let stream = Arc::new(UserBashStreamSink {
        events: events.clone(),
        request_id,
        args: serde_json::json!({
            "command": command,
            "userBash": true,
            "excludeFromContext": exclude_from_context,
        }),
        state: std::sync::Mutex::new(LiveBashTail::new()),
    });
    let (output, exit_code, cancelled) = match outcome {
        pir_core::agent_session::UserBashOutcome::Handled {
            output,
            exit_code,
            cancelled,
            truncated,
            full_output_path,
            full_output_error,
        } => {
            // Upstream records the extension-supplied `BashResult` like a
            // local one (`recordBashResult`), so the transcript keeps the
            // handler's own exit code and spill path (PIR-BIN-137). The old
            // `[extension reported an error]` suffix existed only because the
            // two-field `{output, isError}` reduction had thrown the code
            // away; a non-zero `exitCode` now renders from the record itself.
            let result = pir_core::agent_session::BashResult {
                output: output.clone(),
                exit_code: exit_code.map(|code| code as i32),
                cancelled,
                truncated,
                full_output_path,
                full_output_error,
            };
            session
                .record_extension_bash_result_at_generation(
                    command,
                    &result,
                    exclude_from_context,
                    generation,
                )
                .await;
            (output, exit_code.map(|code| code as i32), cancelled)
        }
        pir_core::agent_session::UserBashOutcome::Operations { operations } => {
            // The extension supplied custom `BashOperations`. Upstream
            // interactive-mode passes them into `executeBash`, whose executor
            // runs the operations through the extension runtime, streams the
            // same `bash_execution_update` events as a local command, and
            // records the result itself. They are therefore executed here
            // (not reported as a placeholder) and not recorded twice, and
            // their chunks stream through the same live sink.
            let result = session
                .execute_user_bash_operations(
                    &operations,
                    command,
                    exclude_from_context,
                    Some(stream.callback()),
                    generation,
                )
                .await;
            (result.output, result.exit_code, result.cancelled)
        }
        // Upstream interactive-mode does not fall back to local execution when
        // a user_bash handler failed (P1-1); the failed attempt is still a
        // transcript fact, recorded as cancelled.
        pir_core::agent_session::UserBashOutcome::Aborted { errors } => {
            // The extension's own failure message is what the user needs to
            // see (upstream reports every handler error through the runtime's
            // `onError`); the generic sentence is the fallback for an abort with
            // no recorded error.
            let output = match errors.last() {
                Some(error) => format!("bash command not run: {}", error.error),
                None => "bash command not run: a user_bash extension handler failed".to_string(),
            };
            let result = pir_core::agent_session::BashResult {
                output: output.clone(),
                exit_code: None,
                cancelled: true,
                truncated: false,
                full_output_path: None,
                full_output_error: None,
            };
            session
                .record_bash_result_at_generation(
                    command,
                    &result,
                    exclude_from_context,
                    generation,
                )
                .await;
            (output, None, true)
        }
        pir_core::agent_session::UserBashOutcome::Local => {
            // The executor records the result itself (context or non-context
            // for `!!`), kills the process tree on abort, and streams chunks
            // through `bash_execution_update` AND the live sink (upstream
            // passes its component `onChunk` down the same call).
            let result = session
                .execute_bash_with_id_at_generation(
                    command,
                    exclude_from_context,
                    None,
                    Some(stream.callback()),
                    generation,
                )
                .await;
            (result.output, result.exit_code, result.cancelled)
        }
    };
    // A switch during the command leaves the completion with nowhere to land:
    // the outgoing transcript is persisted by the switch, and the UI's own
    // bash state was reset with it. Do not draw a block into the new session.
    if !session.session_storage_generation_matches(generation) {
        return;
    }
    // The `userBash` marker selects the dedicated block rendering;
    // `exitCode` feeds the `(exit N)` status tail (bash-execution.ts:194-196)
    // and `cancelled` the aborted state.
    let mut args = serde_json::json!({
        "command": command,
        "userBash": true,
        "excludeFromContext": exclude_from_context,
    });
    if let Some(code) = exit_code {
        args["exitCode"] = serde_json::json!(code);
    }
    if cancelled {
        args["cancelled"] = serde_json::json!(true);
    }
    let _ = events.send(WorkerEvent::ToolUpdate {
        call_id: None,
        request_id: Some(request_id),
        tool_name: "bash".to_string(),
        args,
        output,
        is_error: false,
        blocked: false,
        details: None,
        images: Vec::new(),
        partial: false,
    });
}

/// Persist the global default model (`defaultProvider`/`defaultModel`) and,
/// for a non-empty scope, add it to the session scope + `enabledModels`
/// (upstream `setModel(model, { persist: true })` →
/// `_addPersistedDefaultToNonEmptyScope`).
pub(crate) fn persist_default_model(
    session: &pir_core::agent_session::AgentSession,
    provider: &str,
    model_id: &str,
) -> Result<(), String> {
    let cwd_text = super::current_cwd_text();
    let cwd = std::path::Path::new(&cwd_text);
    let agent_dir = super::global_agent_dir();
    let mut manager = pir_core::config::settings::SettingsManager::load(
        &agent_dir,
        &cwd.join(".pi"),
        cwd,
        pir_core::config::trust::resolve_cwd_trust(cwd, &agent_dir),
    );
    manager.set_global_field("defaultProvider", serde_json::json!(provider));
    manager.set_global_field("defaultModel", serde_json::json!(model_id));
    // Upstream `_addPersistedDefaultToNonEmptyScope`
    // (agent-session.ts:2499-2511): with a model scope active the saved model
    // JOINS the session scope, and a non-empty persisted `enabledModels` list
    // gains the `provider/id` reference (case-insensitive dedupe). An empty
    // `enabledModels` setting is left empty.
    let scoped = session.scoped_models();
    if !scoped.is_empty()
        && !scoped
            .iter()
            .any(|scoped| scoped.model.provider == provider && scoped.model.id == model_id)
    {
        if let Some(model) = session.find_model(provider, model_id) {
            let mut updated = scoped;
            updated.push(pir_core::ai::providers::ScopedModel {
                model,
                thinking_level: None,
            });
            session.set_scoped_models(updated);
        }
    }
    if manager
        .settings
        .enabled_models
        .as_ref()
        .is_some_and(|models| !models.is_empty())
    {
        let reference = format!("{provider}/{model_id}");
        let mut enabled = manager.settings.enabled_models.clone().unwrap_or_default();
        if !enabled
            .iter()
            .any(|pattern| pattern.eq_ignore_ascii_case(&reference))
        {
            enabled.push(reference);
            manager.set_global_field("enabledModels", serde_json::json!(enabled));
        }
    }
    match manager.drain_errors().first() {
        Some(error) => Err(format!("Default model not saved: {}", error.message)),
        None => Ok(()),
    }
}

/// Persist the global default thinking level (`defaultThinkingLevel`).
///
/// This is the persistence half of an explicit thinking pick (selector
/// confirm, `/thinking <level>`, ctrl+s). Public as a test seam: the worker
/// command wrapper is not callable without a live session.
#[doc(hidden)]
pub fn persist_default_thinking(level: &str) -> Result<(), String> {
    let cwd_text = super::current_cwd_text();
    let cwd = std::path::Path::new(&cwd_text);
    let agent_dir = super::global_agent_dir();
    let mut manager = pir_core::config::settings::SettingsManager::load(
        &agent_dir,
        &cwd.join(".pi"),
        cwd,
        pir_core::config::trust::resolve_cwd_trust(cwd, &agent_dir),
    );
    manager.set_global_field("defaultThinkingLevel", serde_json::json!(level));
    match manager.drain_errors().first() {
        Some(error) => Err(format!(
            "Default thinking level not saved: {}",
            error.message
        )),
        None => Ok(()),
    }
}
