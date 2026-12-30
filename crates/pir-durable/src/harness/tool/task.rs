use super::*;

// ─── The task ───────────────────────────────────────────────────────────────

/// Initial checkpoint of a new tool task.
pub(super) fn tool_initial(_input: &Value) -> Value {
    ToolTaskCheckpoint::Call.to_value()
}

/// Version 1 had only model-issued calls; version 2 adds `kind` to the input.
pub(super) fn migrate_tool_task(
    _from: i64,
    input: &Value,
    checkpoint: &Value,
) -> Result<Migrated, String> {
    let input = ToolTaskInput::from_value(input)?;
    Ok(Migrated {
        input: input.to_value(),
        checkpoint: ToolTaskCheckpoint::from_value(checkpoint).to_value(),
    })
}

/// Build the built-in `pi.tool` task around `host`.
///
/// Version 2, phases `call` and `execute`, one abort handler.
pub fn tool_task(host: Arc<dyn ToolHost>) -> Result<Task, TaskDefinitionError> {
    define_task(TOOL_TASK_NAME, TOOL_TASK_VERSION, tool_initial)
        .phase("call", phase_handler(run_call_phase))
        .phase("execute", phase_handler(run_execute_phase))
        .abort(phase_handler(run_abort_phase))
        .migrate_with_input(migrate_tool_task)
        .hooks(Arc::new(ToolHostHolder(host)))
        .build()
}

/// `call`: resolve, validate, hook, record intent, execute, settle.
pub(super) fn run_call_phase<'a>(
    task: &'a RunningTask,
    runtime: &'a TaskRuntime,
    context: Context,
) -> BoxFuture<'a, ()> {
    Box::pin(async move {
        let host = host_or_panic(runtime);
        let input = input_or_panic(&task.input);
        let call = read_call_or_panic(runtime, host.as_ref(), &input, context.clone()).await;
        let tool = match resolve_tool(runtime, host.as_ref(), &input, call.name(), context.clone())
            .await
        {
            Ok(Some(tool)) => tool,
            Ok(None) => {
                let error = harness_error(
                    "tool_unavailable",
                    format!("Tool {} is not available", call.name()),
                );
                settle(
                    runtime,
                    host.as_ref(),
                    &input,
                    &call,
                    SettleCall {
                        ending: Ending::Completed,
                        result: error,
                        context,
                        duration_ms: None,
                    },
                )
                .await;
                return;
            }
            Err(message) => panic!("{message}"),
        };
        let mut args = match prepare_and_validate(
            host.as_ref(),
            &tool,
            &call,
            arguments_object(&call.as_call().arguments),
        ) {
            Ok(arguments) => arguments,
            Err(message) => {
                let error = harness_error("invalid_arguments", message);
                settle(
                    runtime,
                    host.as_ref(),
                    &input,
                    &call,
                    SettleCall {
                        ending: Ending::Completed,
                        result: error,
                        context,
                        duration_ms: None,
                    },
                )
                .await;
                return;
            }
        };
        // `beforeTool`: the first block wins, otherwise `arguments` replace the
        // call's arguments; a throw blocks.
        let hooks = hooks_for(runtime, host.as_ref(), context.clone()).await;
        let api = ToolHookApi {
            runtime: runtime.clone(),
        };
        let mut block: Option<String> = None;
        for hook in &hooks.hooks.before {
            if block.is_some() {
                break;
            }
            match hook(call.clone(), &api, context.clone()).await {
                Ok(Some(decision)) => {
                    if decision.block.is_some() {
                        block = decision.block;
                    } else if let Some(arguments) = decision.arguments {
                        args = arguments;
                    }
                }
                Ok(None) => {}
                Err(message) => {
                    if runtime.signal().is_aborted() {
                        panic!("{message}");
                    }
                    block = Some(message);
                }
            }
        }
        if let Some(reason) = block {
            let error = harness_error("blocked", format!("Tool call blocked: {reason}"));
            settle(
                runtime,
                host.as_ref(),
                &input,
                &call,
                SettleCall {
                    ending: Ending::Completed,
                    result: error,
                    context,
                    duration_ms: None,
                },
            )
            .await;
            return;
        }
        let final_args = match prepare_and_validate(host.as_ref(), &tool, &call, args) {
            Ok(arguments) => strict_object(arguments),
            Err(message) => {
                let error = harness_error("invalid_arguments", message);
                settle(
                    runtime,
                    host.as_ref(),
                    &input,
                    &call,
                    SettleCall {
                        ending: Ending::Completed,
                        result: error,
                        context,
                        duration_ms: None,
                    },
                )
                .await;
                return;
            }
        };
        let replay = tool.replay;
        // A nested slot shows the arguments the call runs with; compared with
        // the input the slot got at admission.
        let changed = match &input {
            ToolTaskInput::Nested { call: original, .. } => !json_equal(
                &Value::Object(arguments_object(&original.arguments)),
                &Value::Object(final_args.clone()),
            ),
            ToolTaskInput::Model { .. } => false,
        };
        let intent = ToolTaskCheckpoint::Execute {
            arguments: final_args.clone(),
            replay,
        }
        .to_value();
        // Read before the commit: a transaction cannot read storage.
        let mut draft = match read_live(runtime, runtime.conversation_id()).await {
            Ok(draft) => draft,
            Err(error) => panic!("{error}"),
        };
        let task_id = runtime.task_id();
        if let Some(location) = find_tool_slot(&live_from_object(&draft.value), task_id) {
            if let Some(slot) = slot_mut(&mut draft.value, location) {
                slot.insert("status".to_owned(), Value::String("running".to_owned()));
                if changed && slot.contains_key("parentTaskId") {
                    slot.insert("arguments".to_owned(), Value::Object(final_args.clone()));
                }
            }
        }
        if let Err(error) = stage_draft(
            runtime,
            draft,
            Some(NextTaskState::Running { checkpoint: intent }),
            context.clone(),
        )
        .await
        {
            panic!("{error}");
        }
        run(
            runtime,
            host.as_ref(),
            &input,
            &call,
            &tool,
            final_args,
            context,
        )
        .await;
    })
}

/// `execute`: recovery after intent; rerun only when the stored and current
/// policy both say `safe`.
pub(super) fn run_execute_phase<'a>(
    task: &'a RunningTask,
    runtime: &'a TaskRuntime,
    context: Context,
) -> BoxFuture<'a, ()> {
    Box::pin(async move {
        let host = host_or_panic(runtime);
        let input = input_or_panic(&task.input);
        let (args, replay) = match ToolTaskCheckpoint::from_value(&task.checkpoint) {
            ToolTaskCheckpoint::Execute { arguments, replay } => (arguments, replay),
            // Not the phase a `call` checkpoint runs; resolve it again.
            ToolTaskCheckpoint::Call => {
                return run_call_phase(task, runtime, context).await;
            }
        };
        let call = read_call_or_panic(runtime, host.as_ref(), &input, context.clone()).await;
        let tool = match resolve_tool(runtime, host.as_ref(), &input, call.name(), context.clone())
            .await
        {
            Ok(tool) => tool,
            Err(message) => panic!("{message}"),
        };
        let replay_safe_tool = if replay == ReplayPolicy::Safe {
            tool.as_ref()
                .filter(|tool| tool.replay == ReplayPolicy::Safe)
        } else {
            None
        };
        if let Some(tool) = replay_safe_tool {
            // The rerun reports from scratch; clear what the interrupted attempt
            // published.
            let task_id = runtime.task_id();
            if let Ok(mut draft) = read_live(runtime, runtime.conversation_id()).await {
                if let Some(location) = find_tool_slot(&live_from_object(&draft.value), task_id) {
                    if let Some(slot) = slot_mut(&mut draft.value, location) {
                        clear_progress_raw(slot);
                    }
                }
                let _ = stage_draft(runtime, draft, None, context.clone()).await;
            }
            run(runtime, host.as_ref(), &input, &call, tool, args, context).await;
            return;
        }
        let message = format!(
            "Tool {} was interrupted and may have partially run",
            call.name()
        );
        // `failed` records cancellation intent, so the call's owned
        // conversations, left unsupervised, are aborted.
        // The result comes from the slot's durable partial.
        let slot = read_live(runtime, runtime.conversation_id())
            .await
            .ok()
            .and_then(|draft| slot_progress(&draft.value, runtime.task_id()));
        let result = from_slot(slot.as_ref(), "interrupted", &message);
        settle(
            runtime,
            host.as_ref(),
            &input,
            &call,
            SettleCall {
                ending: Ending::Failed {
                    message: message.clone(),
                },
                result,
                context,
                duration_ms: None,
            },
        )
        .await;
    })
}

/// `abort`: settle, saying whether the call may have run.
pub(super) fn run_abort_phase<'a>(
    task: &'a RunningTask,
    runtime: &'a TaskRuntime,
    context: Context,
) -> BoxFuture<'a, ()> {
    Box::pin(async move {
        let host = host_or_panic(runtime);
        let input = input_or_panic(&task.input);
        let call = read_call_or_panic(runtime, host.as_ref(), &input, context.clone()).await;
        let name = call.name();
        let (code, message) = if task.abort_reason.as_deref() != Some("restart") {
            ("aborted", format!("Tool {name} was aborted"))
        } else if matches!(
            ToolTaskCheckpoint::from_value(&task.checkpoint),
            ToolTaskCheckpoint::Execute { .. }
        ) {
            (
                "interrupted",
                format!("Tool {name} was interrupted by a restart and may have partially run"),
            )
        } else {
            (
                "abandoned",
                format!("Tool {name} was not started: its caller ended with a restart"),
            )
        };
        let slot = read_live(runtime, runtime.conversation_id())
            .await
            .ok()
            .and_then(|draft| slot_progress(&draft.value, runtime.task_id()));
        let result = from_slot(slot.as_ref(), code, &message);
        settle(
            runtime,
            host.as_ref(),
            &input,
            &call,
            SettleCall {
                ending: Ending::Aborted,
                result,
                context,
                duration_ms: None,
            },
        )
        .await;
    })
}

pub(super) fn host_or_panic(runtime: &TaskRuntime) -> Arc<dyn ToolHost> {
    match host_for(runtime) {
        Ok(host) => host,
        Err(message) => panic!("{message}"),
    }
}

pub(super) fn input_or_panic(value: &Value) -> ToolTaskInput {
    match ToolTaskInput::from_value(value) {
        Ok(input) => input,
        Err(message) => panic!("{message}"),
    }
}

/// Remove what a tool published while running.
pub(super) fn clear_progress_raw(slot: &mut serde_json::Map<String, Value>) {
    for key in [
        "output",
        "droppedBytes",
        "droppedLines",
        "details",
        "diagnostics",
    ] {
        slot.remove(key);
    }
}

// ─── Reading the call and resolving the tool ────────────────────────────────

/// The call: from the input for a nested call, which hooks see with its parent,
/// else from the assistant entry.
pub(super) async fn read_call(
    runtime: &TaskRuntime,
    host: &dyn ToolHost,
    input: &ToolTaskInput,
    context: Context,
) -> Result<ToolHookCall, String> {
    if let ToolTaskInput::Nested {
        parent,
        parent_call_id,
        call,
        ..
    } = input
    {
        return Ok(ToolHookCall {
            call: call.clone(),
            parent: Some(ParentCall {
                task_id: *parent,
                call_id: parent_call_id.clone(),
            }),
        });
    }
    let ToolTaskInput::Model { assistant, call_id } = input else {
        unreachable!("every non-nested input is model-issued");
    };
    let entry = host.entry(runtime, *assistant, context).await?;
    let message = match entry
        .as_ref()
        .and_then(|entry| entry.model.as_ref())
        .and_then(|model| model.first())
    {
        Some(value) => Some(Message::deserialize(value).map_err(|error| {
            format!(
                "Entry {} has an unreadable model message: {error}",
                assistant.as_i64()
            )
        })?),
        None => None,
    };
    let call = message.and_then(|message| match message {
        Message::Assistant(assistant) => {
            assistant.content.into_iter().find_map(|block| match block {
                ContentBlock::ToolCall(call) if call.id == *call_id => Some(call),
                _ => None,
            })
        }
        _ => None,
    });
    match call {
        Some(call) => Ok(ToolHookCall { call, parent: None }),
        None => Err(format!(
            "Entry {} has no tool call {call_id}",
            assistant.as_i64()
        )),
    }
}

pub(super) async fn read_call_or_panic(
    runtime: &TaskRuntime,
    host: &dyn ToolHost,
    input: &ToolTaskInput,
    context: Context,
) -> ToolHookCall {
    match read_call(runtime, host, input, context).await {
        Ok(call) => call,
        Err(message) => panic!("{message}"),
    }
}

/// The called tool: among the tools the model is offered for a model-issued
/// call, else among those tools may call.
pub(super) async fn resolve_tool(
    runtime: &TaskRuntime,
    host: &dyn ToolHost,
    input: &ToolTaskInput,
    name: &str,
    context: Context,
) -> Result<Option<ToolRegistration>, String> {
    let agent = host.agent(runtime, context).await?;
    let found = if input.is_nested() {
        agent.callable.iter().find(|tool| tool.name == name)
    } else {
        agent.tools.iter().find(|tool| tool.name == name)
    };
    Ok(found.cloned())
}

/// Repair, then validate and coerce a call's arguments.
pub(super) fn prepare_and_validate(
    host: &dyn ToolHost,
    tool: &ToolRegistration,
    call: &ToolHookCall,
    arguments: JsonObject,
) -> Result<JsonObject, String> {
    let prepared = host.prepare_arguments(tool, arguments)?;
    host.validate_arguments(tool, call.as_call(), &prepared)
}

/// Strict JSON: drop absent values, which the slot and the checkpoint cannot
/// hold.
pub(super) fn strict_object(value: JsonObject) -> JsonObject {
    match serde_json::to_value(Value::Object(value)) {
        Ok(Value::Object(object)) => object,
        _ => JsonObject::new(),
    }
}

/// The `pi.tool` hooks the conversation's agent registers, with the extension
/// behind each `afterTool` handler.
#[derive(Default)]
pub(super) struct ResolvedToolHooks {
    pub(super) hooks: ToolHooks,
    /// Parallel to `hooks.after`; a short list leaves the tail unknown.
    pub(super) after_extensions: Vec<Option<String>>,
}

pub(super) async fn hooks_for(
    runtime: &TaskRuntime,
    host: &dyn ToolHost,
    context: Context,
) -> ResolvedToolHooks {
    match host.agent(runtime, context).await {
        Ok(agent) => ResolvedToolHooks {
            hooks: host.hooks(&agent),
            after_extensions: host.after_hook_extensions(&agent),
        },
        Err(_) => ResolvedToolHooks::default(),
    }
}

/// Read the conversation's `pi.live` document just before a commit writes it.
pub(super) async fn read_live(
    runtime: &TaskRuntime,
    conversation: ConversationId,
) -> Result<Draft, TaskRuntimeError> {
    let address = live_address(conversation).map_err(TaskRuntimeError::Invalid)?;
    Draft::read(runtime, &address, DocKind::Live).await
}

// ─── Executing and settling ─────────────────────────────────────────────────

/// How a tool task ends; the result entry is appended either way.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) enum Ending {
    /// The call ran to a result, error or not.
    Completed,
    /// A caller aborted it.
    Aborted,
    /// Execution threw or was interrupted; records cancellation intent.
    Failed {
        /// Why the task ended `failed`.
        message: String,
    },
}

/// Execute with the resolved implementation, then settle its result.
pub(super) async fn run(
    runtime: &TaskRuntime,
    host: &dyn ToolHost,
    input: &ToolTaskInput,
    call: &ToolHookCall,
    tool: &ToolRegistration,
    args: JsonObject,
    context: Context,
) {
    let limits = host.output_limits(tool);
    let reported = Arc::new(Mutex::new(Reported {
        output: OutputBuffer::new(limits),
        limits,
        diagnostics: Vec::new(),
        details: None,
    }));
    let streams = input.streams_progress();
    let ended = Arc::new(AtomicBool::new(false));
    let interval = host.settings(runtime).progress.output_interval_ms;
    let progress = publish_progress(
        runtime,
        reported.clone(),
        streams,
        interval,
        context.clone(),
    );

    let api = ToolExecutionApi {
        runtime,
        host,
        input,
        call,
        reported: reported.clone(),
        progress: &progress,
        ended: &ended,
        sequence: AtomicU64::new(0),
        made_memo: tokio::sync::Mutex::new(()),
        telemetry: host.telemetry(),
    };

    let mut ending = Ending::Completed;
    let started = Instant::now();
    let executed = AssertUnwindSafe(host.execute(tool, args, &api, context.clone()))
        .catch_unwind()
        .await;
    let duration_ms = Some(started.elapsed().as_millis().min(u128::from(u64::MAX)) as u64);
    let result = match executed {
        Ok(Ok(result)) => result,
        Ok(Err(message)) => {
            // A throw ends the task `failed`, which cancels what the call owns;
            // it no longer supervises it. The error text is already in the
            // result.
            ending = Ending::Failed {
                message: format!("Tool {} threw", call.name()),
            };
            ToolExecutionResult {
                output: Vec::new(),
                structured_output: None,
                is_error: Some(true),
                details: None,
                diagnostics: vec![tool_diagnostic("tool_error", message)],
                usage: None,
                control: None,
            }
        }
        Err(payload) => {
            if runtime.signal().is_aborted() {
                let message = panic_message(payload);
                let pending = progress.stop().await;
                ended.store(true, Ordering::Release);
                // The abort already failed the call; its waiters must not be
                // told the commit succeeded.
                for waiter in pending.into_waiters() {
                    let _ = waiter.send(Err(message.clone()));
                }
                panic!("{message}");
            }
            ending = Ending::Failed {
                message: format!("Tool {} threw", call.name()),
            };
            ToolExecutionResult {
                output: Vec::new(),
                structured_output: None,
                is_error: Some(true),
                details: None,
                diagnostics: vec![tool_diagnostic("tool_error", panic_message(payload))],
                usage: None,
                control: None,
            }
        }
    };
    ended.store(true, Ordering::Release);
    {
        let mut reported = reported
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        reported.output.end();
    }
    // Details still waiting for a progress commit settle with the terminal
    // commit, the final flush.
    let stopped = progress.stop().await;
    let stop_timed_out = stopped.timed_out();
    let snapshot = {
        let reported = reported
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        ReportedSnapshot {
            output: reported.output.snapshot(),
            limits: reported.limits,
            diagnostics: reported.diagnostics.clone(),
            details: reported.details.clone(),
        }
    };
    let settled = final_result(
        runtime,
        host,
        input,
        call,
        FinalResult {
            tool,
            result,
            reported: &snapshot,
            context: context.clone(),
        },
    )
    .await;
    settle(
        runtime,
        host,
        input,
        call,
        SettleCall {
            ending,
            result: settled,
            context,
            duration_ms,
        },
    )
    .await;
    for waiter in stopped.into_waiters() {
        // A commit that outlived the stop deadline never ran: report the
        // timeout instead of a success the log does not contain.
        let _ = if stop_timed_out {
            waiter.send(Err(
                "the last progress commit did not settle before the call ended".to_owned(),
            ))
        } else {
            waiter.send(Ok(()))
        };
    }
}

pub(super) fn utf8_len(text: &str) -> u64 {
    text.len() as u64
}

pub(super) fn details_json(details: Option<&Value>) -> String {
    serde_json::to_string(&details.cloned().unwrap_or(Value::Null))
        .unwrap_or_else(|_| "null".to_owned())
}

/// What the last progress commit wrote.
#[derive(Clone, Default)]
pub(super) struct Written {
    pub(super) text: String,
    pub(super) details: Option<Value>,
    pub(super) diagnostics: usize,
}

/// What a running tool reported through its api.
#[derive(Clone)]
pub(super) struct ReportedSnapshot {
    pub(super) output: BoundedOutput,
    pub(super) limits: OutputLimits,
    pub(super) diagnostics: Vec<ToolDiagnostic>,
    pub(super) details: Option<Value>,
}

/// Throttled commits of what the tool reported into its slot, in `pi.live`.
/// Each writes only what changed since the last one; none when `enabled` is
/// false.
pub(super) fn publish_progress(
    runtime: &TaskRuntime,
    reported: Arc<Mutex<Reported>>,
    enabled: bool,
    interval_ms: u64,
    context: Context,
) -> Progress {
    let runtime_for_write = runtime.clone();
    let written = Arc::new(Mutex::new(Written::default()));
    let write: Arc<dyn Fn() -> BoxFuture<'static, Result<u64, String>> + Send + Sync> =
        Arc::new(move || {
            let runtime = runtime_for_write.clone();
            let reported = reported.clone();
            let written = written.clone();
            let context = context.clone();
            Box::pin(async move {
                if !enabled {
                    return Ok(0);
                }
                // Capture everything synchronously: the tool keeps reporting
                // while the commit is in flight.
                let previous = written
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .clone();
                let (snapshot, current, added) = {
                    let reported = reported
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner);
                    let snapshot = reported.output.snapshot();
                    let current = Written {
                        text: snapshot.text.clone(),
                        details: reported.details.clone(),
                        diagnostics: reported.diagnostics.len(),
                    };
                    let added = reported
                        .diagnostics
                        .get(previous.diagnostics.min(reported.diagnostics.len())..)
                        .unwrap_or_default()
                        .to_vec();
                    (snapshot, current, added)
                };
                let details_changed = current.details != previous.details;
                // What the commit writes, as the differ sees the string: an
                // append, or a trim plus the text after the shared part.
                let mut bytes = 0u64;
                if current.text != previous.text {
                    let shared = if current.text.starts_with(previous.text.as_str()) {
                        previous.text.len()
                    } else {
                        overlap(&previous.text, &current.text, 65_536)
                    };
                    let from = shared.min(current.text.len());
                    bytes += utf8_len(&current.text[from..]);
                }
                if details_changed {
                    bytes += utf8_len(&details_json(current.details.as_ref()));
                }
                if !added.is_empty() {
                    bytes += utf8_len(
                        &serde_json::to_string(&added).unwrap_or_else(|_| "[]".to_owned()),
                    );
                }
                let conversation = runtime.conversation_id();
                let task_id = runtime.task_id();
                let mut draft = read_live(&runtime, conversation)
                    .await
                    .map_err(|error| error.to_string())?;
                if let Some(location) = find_tool_slot(&live_from_object(&draft.value), task_id) {
                    if let Some(slot) = slot_mut(&mut draft.value, location) {
                        // REMINDER: assign `output` as one string field, so the
                        // differ sees an append rather than the whole window.
                        if slot.get("output").and_then(Value::as_str).unwrap_or("") != current.text
                        {
                            slot.insert("output".to_owned(), Value::String(current.text.clone()));
                        }
                        if snapshot.dropped_bytes > 0 {
                            slot.insert(
                                "droppedBytes".to_owned(),
                                Value::from(snapshot.dropped_bytes),
                            );
                        }
                        if snapshot.dropped_lines > 0 {
                            slot.insert(
                                "droppedLines".to_owned(),
                                Value::from(snapshot.dropped_lines),
                            );
                        }
                        // Details leaf by leaf, and new diagnostics appended.
                        if details_changed {
                            match current.details.clone() {
                                Some(details) => assign_json(slot, "details", details),
                                None => {
                                    slot.remove("details");
                                }
                            }
                        }
                        if !added.is_empty() {
                            let list = slot
                                .entry("diagnostics".to_owned())
                                .or_insert_with(|| Value::Array(Vec::new()));
                            if let Some(list) = list.as_array_mut() {
                                for diagnostic in &added {
                                    if let Ok(value) = serde_json::to_value(diagnostic) {
                                        list.push(value);
                                    }
                                }
                            }
                        }
                    }
                }
                stage_draft_with_options(&runtime, draft, None, context, CommitOptions::deferred())
                    .await?;
                *written
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner) = current;
                Ok(bytes)
            })
        });
    let on_error: Arc<dyn Fn(String) + Send + Sync> = Arc::new(|_message: String| {});
    // Upstream's `progressClock()`: after the invocation ends nothing more
    // commits, and the clock answers with the last time it read.
    let now = {
        let runtime = runtime.clone();
        let last = std::sync::atomic::AtomicI64::new(0);
        Arc::new(move || {
            if let Ok(value) = runtime.now() {
                last.store(value, Ordering::SeqCst);
            }
            last.load(Ordering::SeqCst)
        }) as Arc<dyn Fn() -> i64 + Send + Sync>
    };
    Progress::new(write, on_error, interval_ms, now)
}

/// Stage one draft on one runtime commit, optionally with the task's next
/// state.
pub(super) async fn stage_draft(
    runtime: &TaskRuntime,
    draft: Draft,
    next: Option<NextTaskState>,
    context: Context,
) -> Result<(), String> {
    stage_draft_with_options(runtime, draft, next, context, CommitOptions::default()).await
}

/// [`stage_draft`] with explicit commit options; the progress throttle defers
/// its writes (`PROGRESS_COMMIT`).
pub(super) async fn stage_draft_with_options(
    runtime: &TaskRuntime,
    draft: Draft,
    next: Option<NextTaskState>,
    context: Context,
    options: CommitOptions,
) -> Result<(), String> {
    runtime
        .commit_with_options(
            move |tx, _record| {
                Box::pin(async move {
                    draft.stage(tx);
                    Ok(next)
                })
            },
            context,
            options,
        )
        .await
        .map_err(|error| error.to_string())
}

// ─── The settled result ─────────────────────────────────────────────────────

/// What programs get of a tool's output when it declares no schema: one text
/// item as its string, one image as itself, nothing as `""`, and anything else
/// as the content list.
#[must_use]
pub fn output_value(output: &[ContentBlock]) -> Value {
    match output {
        [] => Value::String(String::new()),
        [only] => match only {
            ContentBlock::Text(text) => Value::String(text.text.clone()),
            other => serde_json::to_value(other).unwrap_or(Value::Null),
        },
        many => serde_json::to_value(many).unwrap_or(Value::Null),
    }
}

/// Why a result's `structured_output` breaks the tool's contract, or `None` when
/// it keeps it.
pub(super) fn structured_output_error(
    host: &dyn ToolHost,
    tool: &ToolRegistration,
    result: &ToolExecutionResult,
) -> Option<String> {
    let schema = host.structured_output_schema(tool);
    let value = result.structured_output.as_ref();
    match (schema, value) {
        (None, None) => None,
        (None, Some(_)) => Some(format!(
            "Tool {} returned structuredOutput but declares no structuredOutputSchema",
            tool.name
        )),
        (Some(_), None) => {
            if result.is_error() {
                None
            } else {
                Some(format!("Tool {} returned no structuredOutput", tool.name))
            }
        }
        (Some(schema), Some(value)) => host.check_structured_output(&schema, value).map(|why| {
            format!(
                "Tool {} returned structuredOutput that does not match its schema: {why}",
                tool.name
            )
        }),
    }
}

/// The tool registration and reported state one result is settled against.
pub(super) struct FinalResult<'a> {
    pub(super) tool: &'a ToolRegistration,
    pub(super) result: ToolExecutionResult,
    pub(super) reported: &'a ReportedSnapshot,
    pub(super) context: Context,
}

/// The settled result: the tool's result with the retained output and last
/// details as fallbacks, its diagnostics after those reported through the api,
/// `afterTool` applied, explicit text bounded, and `structured_output` checked
/// against the tool's schema, with the Harness's diagnostics last.
///
/// A nested call whose `structured_output` breaks the contract gets an error
/// result without it; a model-issued call only loses it, and the break is
/// reported to the host.
pub(super) async fn final_result(
    runtime: &TaskRuntime,
    host: &dyn ToolHost,
    input: &ToolTaskInput,
    call: &ToolHookCall,
    pending: FinalResult<'_>,
) -> ToolExecutionResult {
    let FinalResult {
        tool,
        result,
        reported,
        context,
    } = pending;
    let mut harness: Vec<ToolDiagnostic> = Vec::new();
    let retained = if result.output.is_empty() {
        Some(reported.output.clone())
    } else {
        None
    };
    let output: Vec<ContentBlock> = match &retained {
        None => result.output.clone(),
        Some(retained) if retained.text.is_empty() => Vec::new(),
        Some(retained) => vec![ContentBlock::Text(TextContent {
            text: retained.text.clone(),
            text_signature: None,
        })],
    };
    let mut diagnostics = reported.diagnostics.clone();
    diagnostics.extend(result.diagnostics.iter().cloned());
    let mut settled = ToolExecutionResult {
        output: output.clone(),
        structured_output: result.structured_output.clone(),
        is_error: result.is_error,
        details: result.details.clone().or_else(|| reported.details.clone()),
        diagnostics,
        usage: result.usage,
        control: result.control.clone(),
    };
    let hooks = hooks_for(runtime, host, context.clone()).await;
    let api = ToolHookApi {
        runtime: runtime.clone(),
    };
    for (index, hook) in hooks.hooks.after.iter().enumerate() {
        match hook(call.clone(), settled.clone(), &api, context.clone()).await {
            Ok(Some(replaced)) => settled = replaced,
            Ok(None) => {}
            Err(message) => {
                if runtime.signal().is_aborted() {
                    panic!("{message}");
                }
                // The hook belongs to an extension, so the failure is an
                // `extension_error` naming it (upstream
                // `runtime.report(error, { extension })`), not a `task_error`
                // about the task's own code.
                let extension = hooks.after_extensions.get(index).cloned().flatten();
                runtime
                    .report_from(
                        format!("afterTool hook failed: {message}"),
                        Some(ReportFrom::Extension { extension }),
                    )
                    .unwrap_or(());
            }
        }
    }
    // The retained output's truncation applies only while `afterTool` kept that
    // output.
    if let Some(retained) = &retained {
        if retained.dropped_bytes > 0 && settled.output == output {
            harness.push(truncated_diagnostic(
                retained.dropped_bytes,
                retained.dropped_lines,
                Some(reported.limits.retain),
            ));
        }
    }
    let bounded = bound_content(&settled.output, reported.limits);
    if bounded.dropped_bytes > 0 {
        harness.push(truncated_diagnostic(
            bounded.dropped_bytes,
            bounded.dropped_lines,
            Some(reported.limits.retain),
        ));
    }
    if let Some(broken) = structured_output_error(host, tool, &settled) {
        settled.structured_output = None;
        if input.is_nested() {
            settled.is_error = Some(true);
            harness.push(tool_diagnostic("invalid_structured_output", broken));
        } else {
            // The model never sees structured output, so its call stands; the
            // host learns of the broken tool. Only names the extension: a
            // failed resolution leaves the report without the name.
            let extension = host
                .agent(runtime, context)
                .await
                .ok()
                .and_then(|agent| tool_extension(&agent, &tool.name).map(str::to_owned));
            runtime
                .report_from(broken, Some(ReportFrom::Extension { extension }))
                .unwrap_or(());
        }
    }
    // Programs get the tool's own value: without a schema, its bounded output.
    // The model reads only `output`, so model-issued calls skip both.
    if input.is_nested() && host.structured_output_schema(tool).is_none() {
        settled.structured_output = Some(output_value(&bounded.content));
    }
    // A schema tool's error result without structured output has its text only
    // in the output, which programs never get: it becomes an error diagnostic,
    // as a thrown error's message does, unless one says what went wrong already.
    if input.is_nested()
        && host.structured_output_schema(tool).is_some()
        && settled.is_error()
        && settled.structured_output.is_none()
        && !settled
            .diagnostics
            .iter()
            .chain(harness.iter())
            .any(|diagnostic| diagnostic.severity == "error")
    {
        let text = bounded
            .content
            .iter()
            .filter_map(|item| match item {
                ContentBlock::Text(text) => Some(text.text.as_str()),
                _ => None,
            })
            .collect::<Vec<_>>()
            .join("\n");
        if !text.is_empty() {
            harness.push(tool_diagnostic("tool_error", text));
        }
    }
    settled.output = bounded.content;
    settled.diagnostics.extend(harness);
    settled
}

/// Bound the text of result content. When the joined text exceeds the limits,
/// the text items are replaced by one bounded item at the position of the first
/// (head) or last (tail) text item; other content is kept.
pub(super) struct BoundedContent {
    pub(super) content: Vec<ContentBlock>,
    pub(super) dropped_bytes: u64,
    pub(super) dropped_lines: u64,
}

pub(super) fn bound_content(content: &[ContentBlock], limits: OutputLimits) -> BoundedContent {
    let joined = content
        .iter()
        .filter_map(|item| match item {
            ContentBlock::Text(text) => Some(text.text.as_str()),
            _ => None,
        })
        .collect::<Vec<_>>()
        .join("");
    let bounded = bound_output(&joined, limits);
    if bounded.dropped_bytes == 0 {
        return BoundedContent {
            content: content.to_vec(),
            dropped_bytes: 0,
            dropped_lines: 0,
        };
    }
    let keep = match limits.retain {
        Retain::Head => content
            .iter()
            .position(|item| matches!(item, ContentBlock::Text(_))),
        Retain::Tail => content
            .iter()
            .rposition(|item| matches!(item, ContentBlock::Text(_))),
    };
    let mut result = Vec::with_capacity(content.len());
    for (index, item) in content.iter().enumerate() {
        match item {
            ContentBlock::Text(text) if Some(index) == keep => {
                result.push(ContentBlock::Text(TextContent {
                    text: bounded.text.clone(),
                    text_signature: text.text_signature.clone(),
                }));
            }
            ContentBlock::Text(_) => {}
            other => result.push(other.clone()),
        }
    }
    BoundedContent {
        content: result,
        dropped_bytes: bounded.dropped_bytes,
        dropped_lines: bounded.dropped_lines,
    }
}

// ─── Settling ───────────────────────────────────────────────────────────────

/// A nested call's result, as stored and returned: strict JSON, without
/// `output`, which only the model reads, and without `control`, which only
/// model-issued calls apply.
#[must_use]
pub fn nested_result(
    task_id: TaskId,
    result: &ToolExecutionResult,
    duration_ms: Option<u64>,
) -> NestedToolExecutionResult {
    NestedToolExecutionResult {
        task_id,
        structured_output: result.structured_output.clone(),
        is_error: result.is_error(),
        details: result.details.clone(),
        diagnostics: result.diagnostics.clone(),
        usage: result.usage,
        duration_ms,
    }
}

/// How a nested call ended, for its slot.
#[must_use]
pub fn summary_of(
    result: &NestedToolExecutionResult,
    output: &[ContentBlock],
) -> NestedToolSummary {
    let error = if result.is_error {
        let mut text = error_text_of(result, output);
        if text.chars().count() > MAX_SUMMARY_ERROR_CHARS {
            text = text.chars().take(MAX_SUMMARY_ERROR_CHARS).collect();
        }
        text
    } else {
        String::new()
    };
    NestedToolSummary {
        is_error: result.is_error,
        duration_ms: result.duration_ms,
        usage: result.usage,
        error: (!error.is_empty()).then_some(error),
    }
}

/// The error messages of a nested result, else the text items of its output.
pub(super) fn error_text_of(result: &NestedToolExecutionResult, output: &[ContentBlock]) -> String {
    let errors: Vec<&str> = result
        .diagnostics
        .iter()
        .filter(|diagnostic| diagnostic.severity == "error")
        .map(|diagnostic| diagnostic.message.as_str())
        .collect();
    if !errors.is_empty() {
        return errors.join("\n");
    }
    output
        .iter()
        .filter_map(|item| match item {
            ContentBlock::Text(text) => Some(text.text.as_str()),
            _ => None,
        })
        .collect::<Vec<_>>()
        .join("\n")
}

/// A document read the settling commit depends on.
///
/// A read failure faults the task (the scheduler catches the panic and settles
/// it `faulted`); treating the document as absent would silently skip aborting
/// the call's nested tasks, marking its slot done, or recording its usage.
/// Only a successful read is a value: none of these reads has an absent case
/// (a missing document reads as its initial value).
pub(super) fn settle_read<T>(read: Result<T, TaskRuntimeError>, what: &str) -> T {
    match read {
        Ok(value) => value,
        Err(error) => panic!("settle could not read {what}: {error}"),
    }
}

/// The ending, result and context one tool call settles with.
pub(super) struct SettleCall {
    pub(super) ending: Ending,
    pub(super) result: ToolExecutionResult,
    pub(super) context: Context,
    pub(super) duration_ms: Option<u64>,
}

/// Commit the tool's terminal state and mark its slot done.
///
/// A model-issued call appends its result entry and ends with the entry ID; a
/// nested call writes its result to the caller's family member, records its
/// usage, and ends with a small receipt. Nested calls this call left running are
/// aborted first, so they report into their slots before the slots below the
/// call leave `pi.live`.
pub(super) async fn settle(
    runtime: &TaskRuntime,
    host: &dyn ToolHost,
    input: &ToolTaskInput,
    call: &ToolHookCall,
    settlement: SettleCall,
) {
    let SettleCall {
        ending,
        result,
        context,
        duration_ms,
    } = settlement;
    let task_id = runtime.task_id();
    let conversation = runtime.conversation_id();
    // Every live nested call the task owns, also those an earlier attempt made
    // and this one never called again. Mark them all before waiting for any: one
    // may run until a sibling is cancelled.
    let owned = settle_read(runtime.owned_tasks().await, "the task's nested calls");
    let nested_ids: Vec<TaskId> = owned
        .iter()
        .filter(|record| {
            record.kind == TOOL_TASK_NAME
                && ToolTaskInput::from_value(&record.input).is_ok_and(|input| input.is_nested())
        })
        .map(|record| record.id)
        .collect();
    for id in &nested_ids {
        let _ = runtime.abort_owned(*id, context.clone()).await;
    }
    let made_nested = runtime
        .memo(MADE_NESTED_CALLS, context.clone())
        .await
        .ok()
        .flatten()
        .and_then(|value| value.as_bool())
        .unwrap_or(false);
    let timestamp = runtime.now().unwrap_or(0);
    let entry_id = if input.is_nested() {
        None
    } else {
        match host.mint_id(runtime).await {
            Ok(id) => Some(EntryId::from_raw(id)),
            Err(message) => panic!("{message}"),
        }
    };

    // Every document the settling commit writes is read here: a transaction
    // cannot read storage.
    let partial = result;
    let mut live_draft = Some(settle_read(
        read_live(runtime, conversation).await,
        "pi.live",
    ));
    let mut member = match input {
        ToolTaskInput::Nested { parent, key, .. } => Some(settle_read(
            Draft::read_member(runtime, *parent, key).await,
            "the nested-call family member",
        )),
        ToolTaskInput::Model { .. } => None,
    };
    let mut usage_draft = match partial.usage {
        Some(_) => match usage_address(conversation) {
            Ok(address) => Some(settle_read(
                Draft::read(runtime, &address, DocKind::Usage).await,
                "pi.usage",
            )),
            Err(_) => None,
        },
        None => None,
    };
    let nested = input
        .is_nested()
        .then(|| nested_result(task_id, &partial, duration_ms));

    let outcome = match &ending {
        Ending::Completed => TaskOutcome::Completed {
            result: Value::Null,
        },
        Ending::Aborted => TaskOutcome::Aborted {
            reason: None,
            result: None,
        },
        Ending::Failed { message } => TaskOutcome::Failed {
            error: TaskOutcomeError {
                message: message.clone(),
                detail: None,
            },
            result: None,
        },
    };
    let task_result = match (input, entry_id) {
        (ToolTaskInput::Nested { .. }, _) => ToolTaskResult::Nested,
        (ToolTaskInput::Model { .. }, Some(entry_id)) => ToolTaskResult::Model {
            entry_id,
            // Tools build control objects freely; a call that did not complete
            // does not apply them.
            control: if matches!(ending, Ending::Completed) {
                strict_control(partial.control.clone())
            } else {
                None
            },
        },
        (ToolTaskInput::Model { .. }, None) => ToolTaskResult::Nested,
    };
    let task_result_value = task_result.to_value();
    // The commit closure is `'static`: borrow nothing from the phase.
    let nested_input = input.is_nested();
    let call = call.as_call().clone();
    let call_name = call.name.clone();
    // Phase-end telemetry: the scheduler ends the phase span after this
    // handler returns, so hand it the tool identity while the resolved call is
    // still in hand. Skipped entirely (no sink, no attributes) when the host
    // has no telemetry.
    if host.telemetry().enabled() {
        let span = context.span_handle().filter(|span| !span.is_none());
        host.tool_phase_end(span, task_id, &call.name, &call.id);
    }

    let commit = runtime
        .commit(
            move |tx, _record| {
                Box::pin(async move {
                    if let Some(mut live) = live_draft.take() {
                        if let Some(location) =
                            find_tool_slot(&live_from_object(&live.value), task_id)
                        {
                            if let Some(slot) = slot_mut(&mut live.value, location) {
                                let nested_slot = slot.contains_key("parentTaskId");
                                if nested_slot == nested_input {
                                    finish_slot(slot);
                                    match (&nested, nested_slot) {
                                        (Some(nested), true) => {
                                            if let Ok(summary) = serde_json::to_value(summary_of(
                                                nested,
                                                &partial.output,
                                            )) {
                                                slot.insert("summary".to_owned(), summary);
                                            }
                                        }
                                        (_, false) => {
                                            if let Some(entry_id) = entry_id {
                                                slot.insert(
                                                    "entry".to_owned(),
                                                    Value::from(entry_id.as_i64()),
                                                );
                                            }
                                        }
                                        _ => {}
                                    }
                                }
                            }
                        }
                        if made_nested {
                            remove_nested_slots(&mut live.value, task_id);
                        }
                        live.stage(tx);
                    }
                    if let (Some(mut member), Some(nested)) = (member.take(), nested.as_ref()) {
                        if let Ok(value) = serde_json::to_value(nested) {
                            member.value.insert("result".to_owned(), value);
                        }
                        member.stage(tx);
                    }
                    if let (Some(mut usage), Some(spend)) = (usage_draft.take(), partial.usage) {
                        record_tool_usage(&mut usage.value, &call_name, &spend);
                        usage.stage(tx);
                    }
                    if let (Some(entry_id), false) = (entry_id, nested_input) {
                        if let Err(message) = append_tool_result(
                            tx,
                            conversation,
                            entry_id,
                            &call,
                            &partial,
                            ToolResultMeta {
                                timestamp,
                                duration_ms,
                            },
                            Some(task_id),
                        ) {
                            return Err(TaskRuntimeError::Invalid(message));
                        }
                    }
                    let outcome = fill_outcome_result(outcome, task_result_value.clone());
                    Ok(Some(NextTaskState::Terminal { outcome }))
                })
            },
            context,
        )
        .await;
    if let Err(error) = commit {
        panic!("{error}");
    }
}

pub(super) fn fill_outcome_result(outcome: TaskOutcome, task_result: Value) -> TaskOutcome {
    match outcome {
        TaskOutcome::Completed { .. } => TaskOutcome::Completed {
            result: task_result,
        },
        TaskOutcome::Aborted { reason, .. } => TaskOutcome::Aborted {
            reason,
            result: Some(task_result),
        },
        TaskOutcome::Failed { error, .. } => TaskOutcome::Failed {
            error,
            result: Some(task_result),
        },
        other => other,
    }
}

/// Drop a control object's absent keys, so the task result is strict JSON.
pub(super) fn strict_control(control: Option<ToolControl>) -> Option<ToolControl> {
    control.and_then(|control| {
        let value = serde_json::to_value(&control).ok()?;
        serde_json::from_value(value).ok()
    })
}

/// A nested call's admission.
pub(super) struct NestedAdmission {
    pub(super) parent_call_id: String,
    pub(super) key: String,
    pub(super) progress: bool,
}

/// Create nested call `key` of the call `parent_call_id`.
///
/// A key already made returns that call's task when it names the same tool and
/// arguments. The child task is created first, because a transaction cannot mint
/// its id; the caller's index member and the nested slot follow in a second
/// commit.
///
/// The boolean is true when the key was already made *and* its member held the
/// result: this call is answered from that stored result (`pi.durable.replay`),
/// not by waiting for a fresh execution.
pub(super) async fn start_nested_call(
    runtime: &TaskRuntime,
    name: &str,
    args: JsonObject,
    admission: NestedAdmission,
    context: Context,
) -> Result<(TaskId, bool), TaskRuntimeError> {
    let key = admission.key;
    let call = ToolCall {
        id: format!("{}/{key}", admission.parent_call_id),
        name: name.to_owned(),
        arguments: object_arguments(&args),
        thought_signature: None,
        namespace: None,
        arguments_error: None,
    };
    let task_id = runtime.task_id();
    // Opened, or checked as already made.
    let mut member = Draft::read_member(runtime, task_id, &key).await?;
    if let Some(existing) = member
        .value
        .get("taskId")
        .and_then(Value::as_i64)
        .map(TaskId::from_raw)
    {
        let record = runtime.get_task(existing).await?;
        let same = record
            .as_ref()
            .and_then(|record| ToolTaskInput::from_value(&record.input).ok())
            .is_some_and(|input| match input {
                ToolTaskInput::Nested { call: original, .. } => {
                    original.name == name
                        && json_equal(
                            &Value::Object(arguments_object(&original.arguments)),
                            &Value::Object(arguments_object(&call.arguments)),
                        )
                }
                ToolTaskInput::Model { .. } => false,
            });
        if !same {
            return Err(TaskRuntimeError::Invalid(format!(
                "Nested call {} was already made with another tool or other arguments",
                call.id
            )));
        }
        let replayed = member.value.get("result").is_some();
        return Ok((existing, replayed));
    }
    let catalogue = runtime.registry();
    let definition = catalogue.task(TOOL_TASK_NAME).ok_or_else(|| {
        TaskRuntimeError::Invalid(format!("Task definition {TOOL_TASK_NAME} is not installed"))
    })?;
    let input = ToolTaskInput::Nested {
        parent: task_id,
        parent_call_id: admission.parent_call_id.clone(),
        key: key.clone(),
        call: call.clone(),
        progress: admission.progress,
    };
    let created = runtime
        .create_task(&definition, input.to_value(), context.clone())
        .await?;
    // The index member and the slot, in one commit.
    let conversation = runtime.conversation_id();
    member
        .value
        .insert("taskId".to_owned(), Value::from(created.as_i64()));
    let mut live_draft = read_live(runtime, conversation).await?;
    let slot = json!({
        "callId": call.id,
        "parentCallId": admission.parent_call_id,
        "parentTaskId": task_id.as_i64(),
        "name": name,
        "taskId": created.as_i64(),
        "arguments": Value::Object(arguments_object(&call.arguments)),
        "status": "pending",
    });
    let list = live_draft
        .value
        .entry("nestedTools".to_owned())
        .or_insert_with(|| Value::Array(Vec::new()));
    if let Some(list) = list.as_array_mut() {
        list.push(slot);
    }
    runtime
        .commit(
            move |tx, _record| {
                Box::pin(async move {
                    member.stage(tx);
                    live_draft.stage(tx);
                    Ok(None)
                })
            },
            context,
        )
        .await?;
    Ok((created, false))
}

/// Explicit nested call keys are path segments of the call ID, so IDs of
/// different nested calls never collide, and are never plain positive integers,
/// which default keys use. `__proto__` stays reserved.
pub fn check_key(key: &str) -> Result<(), String> {
    let positive_integer = !key.is_empty()
        && key.as_bytes()[0] != b'0'
        && key.bytes().all(|byte| byte.is_ascii_digit());
    if key.is_empty() || key.contains('/') || key == "__proto__" || positive_integer {
        return Err(format!(
            "Nested call key {key:?} must be non-empty, without \"/\", not \"__proto__\", and not a positive integer"
        ));
    }
    Ok(())
}
