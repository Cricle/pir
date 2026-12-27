use super::*;

// ─── retry ──────────────────────────────────────────────────────────────────

pub(crate) async fn retry(
    harness: &Arc<GenerationHarness>,
    task: &RunningTask,
    runtime: &TaskRuntime,
    context: DurableContext,
) {
    let GenerationCheckpoint::Retry {
        attempt,
        compacted,
        until,
    } = checkpoint_of(task)
    else {
        return;
    };
    if until > runtime.now().unwrap_or(0) {
        let checkpoint = checkpoint_value(&GenerationCheckpoint::Retry {
            attempt,
            compacted,
            until,
        });
        let _ = runtime.sleep_until(until, checkpoint, context).await;
        return;
    }
    let host = harness.clone();
    let conversation = runtime.conversation_id();
    let _ = runtime
        .commit(
            move |tx, _current| {
                Box::pin(async move {
                    let mut live = load_live_in(&host, tx, conversation)?;
                    live.generation = Some(GenerationState {
                        attempt: attempt + 1,
                        message: None,
                        retry: None,
                        deferred: None,
                    });
                    stage_live_in(&host, tx, conversation, &live)?;
                    Ok(Some(next_running(GenerationCheckpoint::Prepare {
                        attempt: attempt + 1,
                        compacted,
                        overflow: None,
                        threshold: None,
                    })))
                })
            },
            context,
        )
        .await;
}

// ─── poll ───────────────────────────────────────────────────────────────────

pub(crate) async fn poll(
    harness: &Arc<GenerationHarness>,
    task: &RunningTask,
    runtime: &TaskRuntime,
    context: DurableContext,
) {
    let GenerationCheckpoint::Poll {
        attempt,
        compacted,
        model: reference,
        cutoff,
        handle,
        poll_at,
    } = checkpoint_of(task)
    else {
        return;
    };
    if poll_at > runtime.now().unwrap_or(0) {
        let checkpoint = checkpoint_value(&GenerationCheckpoint::Poll {
            attempt,
            compacted,
            model: reference,
            cutoff,
            handle,
            poll_at,
        });
        let _ = runtime.sleep_until(poll_at, checkpoint, context).await;
        return;
    }
    let Some(model) = harness
        .models
        .get_model(&reference.provider, &reference.model_id)
    else {
        return fail_no_model(harness, runtime, Some(reference), context).await;
    };
    let Some(deferred) = harness.models.deferred() else {
        // Open seam: the provider registry has no deferred fetch, so the run
        // cannot be completed. Recorded as `model_error` with the reason.
        return fail_model_error(
            harness,
            runtime,
            format!(
                "Deferred responses are not supported by this host: {}/{} returned a deferred handle",
                reference.provider, reference.model_id
            ),
            context,
        )
        .await;
    };
    let message = match deferred.fetch(&model, &handle).await {
        Ok(message) => message,
        Err(error) => return fail_model_error(harness, runtime, error, context).await,
    };
    let request = Request {
        attempt,
        compacted,
        model: reference,
        cutoff,
        messages: None,
        poll_at: Some(poll_at),
    };
    classify(harness, runtime, request, message, context).await;
}

// ─── answer ─────────────────────────────────────────────────────────────────

/// A final answer; the final boundary places queued items (spec §6).
pub(crate) async fn answer(
    harness: &Arc<GenerationHarness>,
    runtime: &TaskRuntime,
    message: AssistantMessage,
    context: DurableContext,
) {
    let conversation = runtime.conversation_id();
    let now = runtime.now().unwrap_or(0);
    let settings = (harness.settings)();
    let continuation = harness.hooks.on_yield(&message).await;

    let host = harness.clone();
    let catalogue = runtime.registry();
    let answered = runtime
        .commit(
            move |tx, current| {
                Box::pin(async move {
                    // The boundary's active-range start is read inside the
                    // commit (upstream `tx.latestHeadMarker`), so a head placed
                    // by a commit that landed after this phase's read cannot be
                    // missed.
                    let head = tx.latest_head(conversation).await?;
                    let task_id = current.id;
                    let entry =
                        append_assistant_in(&host, tx, conversation, &message, task_id).await?;
                    let boundary = apply_boundary(
                        &host,
                        tx,
                        BoundaryPlacement {
                            conversation,
                            settings: &settings,
                            at: Boundary::Final,
                            head,
                            now,
                            by_task: task_id,
                        },
                    )
                    .await?;
                    let outcome = TaskOutcome::Completed {
                        result: json!({ "entryId": entry.id }),
                    };
                    if let Some(content) = continuation {
                        if boundary.users.is_empty() && !boundary.reset {
                            let user = input_draft(
                                Value::Array(
                                    content
                                        .into_iter()
                                        .map(|block| {
                                            serde_json::to_value(block).unwrap_or(Value::Null)
                                        })
                                        .collect(),
                                ),
                                None,
                                now,
                            );
                            host.store
                                .append_entry(tx, conversation, user, task_id)
                                .await
                                .map_err(TaskRuntimeError::Invalid)?;
                            let next = host
                                .store
                                .create_task(
                                    &catalogue,
                                    tx,
                                    conversation,
                                    TaskDraft {
                                        kind: GENERATION_TASK_NAME,
                                        input: json!({}),
                                        owner: None,
                                        background: false,
                                    },
                                )
                                .await
                                .map_err(TaskRuntimeError::Invalid)?;
                            let mut live = load_live_in(&host, tx, conversation)?;
                            if let Some(run) = live.run.as_mut() {
                                if run.task_id == task_id {
                                    run.task_id = next;
                                }
                            }
                            live.generation = None;
                            stage_live_in(&host, tx, conversation, &live)?;
                            return Ok(Some(NextTaskState::Terminal { outcome }));
                        }
                    }
                    end_run_in(
                        &host,
                        tx,
                        conversation,
                        task_id,
                        &RunSettlement::Done { answer: entry.id },
                    )
                    .await?;
                    if !boundary.users.is_empty() {
                        start_run_in(&host, &catalogue, tx, conversation, &boundary.users).await?;
                    }
                    Ok(Some(NextTaskState::Terminal { outcome }))
                })
            },
            context,
        )
        .await;
    if let Err(error) = answered {
        if !error.releases_task() {
            fault(format!("answer commit failed: {error}"));
        }
    }
}

// ─── tools ──────────────────────────────────────────────────────────────────

/// Append the tool-calling answer and start its tool round (spec §8.3).
pub(crate) async fn start_tool_round(
    harness: &Arc<GenerationHarness>,
    runtime: &TaskRuntime,
    mut request: Request,
    message: AssistantMessage,
    calls: Vec<ToolCall>,
    context: DurableContext,
) {
    let conversation = runtime.conversation_id();
    let now = runtime.now().unwrap_or(0);
    let settings = (harness.settings)();
    // `Request` owns the context it streamed and nothing reads it afterwards,
    // so take it rather than copy the message list.
    let messages = match request.messages.take() {
        Some(messages) => messages,
        None => match harness
            .store
            .context(conversation, Some(request.cutoff))
            .await
        {
            Ok(view) => view.messages.into_vec(),
            Err(error) => {
                return fault(format!(
                    "the tool round could not read the context: {error}"
                ))
            }
        },
    };
    let offered: HashSet<String> = get_current_tools(&messages)
        .into_iter()
        .map(|tool| tool.name)
        .collect();
    let agent_state = harness
        .store
        .document(conversation, DocumentKind::Agent)
        .await
        .unwrap_or_default();
    let agent = harness.agent.resolve(conversation, &agent_state);
    let sequential = settings.tool_execution == ToolExecutionMode::Sequential
        || calls.iter().any(|call| {
            offered.contains(&call.name)
                && agent.tool(&call.name).and_then(|tool| tool.execution_mode)
                    == Some(ToolExecutionMode::Sequential)
        });
    let Some(tools) = harness.tools.clone() else {
        return fault("the tool seam is not wired; a tool round cannot start".to_owned());
    };
    let catalogue = runtime.registry();
    let host = harness.clone();
    let _ = runtime
        .commit(
            move |tx, current| {
                Box::pin(async move {
                    let task_id = current.id;
                    let entry =
                        append_assistant_in(&host, tx, conversation, &message, task_id).await?;
                    let mut slots: Vec<ToolSlot> = Vec::new();
                    let mut round: Vec<TaskId> = Vec::new();
                    let mut pending: Vec<String> = Vec::new();
                    for call in &calls {
                        let mut progress = SlotProgress::new(call.id.clone(), call.name.clone());
                        if !offered.contains(&call.name) {
                            let result = tools
                                .append_error(
                                    tx,
                                    conversation,
                                    call,
                                    "tool_unavailable",
                                    &format!("Tool {} is not available", call.name),
                                    now,
                                )
                                .await
                                .map_err(TaskRuntimeError::Invalid)?;
                            progress.status = SlotStatus::Done;
                            slots.push(ToolSlot {
                                progress,
                                task_id: None,
                                entry: Some(result),
                            });
                            continue;
                        }
                        if sequential && !round.is_empty() {
                            pending.push(call.id.clone());
                            slots.push(ToolSlot {
                                progress,
                                task_id: None,
                                entry: None,
                            });
                            continue;
                        }
                        let child = host
                            .store
                            .create_task(
                                &catalogue,
                                tx,
                                conversation,
                                TaskDraft {
                                    kind: TOOL_TASK_NAME,
                                    input: json!({
                                        "kind": "model",
                                        "assistant": entry.id.as_i64(),
                                        "callId": call.id,
                                    }),
                                    owner: Some(task_id),
                                    background: false,
                                },
                            )
                            .await
                            .map_err(TaskRuntimeError::Invalid)?;
                        round.push(child);
                        slots.push(ToolSlot {
                            progress,
                            task_id: Some(child),
                            entry: None,
                        });
                    }
                    let mut live = load_live_in(&host, tx, conversation)?;
                    live.generation = None;
                    live.tools = Some(slots);
                    stage_live_in(&host, tx, conversation, &live)?;
                    let checkpoint = GenerationCheckpoint::Tools {
                        assistant: entry.id,
                        tools: round.clone(),
                        pending,
                    };
                    Ok(Some(NextTaskState::Waiting {
                        checkpoint: checkpoint_value(&checkpoint),
                        on: round,
                        policy: JoinPolicy::AllSettled,
                    }))
                })
            },
            context,
        )
        .await;
}

pub(crate) async fn tools(
    harness: &Arc<GenerationHarness>,
    task: &RunningTask,
    runtime: &TaskRuntime,
    context: DurableContext,
) {
    let GenerationCheckpoint::Tools {
        assistant,
        tools: round,
        pending,
    } = checkpoint_of(task)
    else {
        return;
    };
    let Some((next, rest)) = pending.split_first() else {
        return finish_tool_round(harness, runtime, assistant, round, context).await;
    };
    let next = next.clone();
    let rest = rest.to_vec();
    let conversation = runtime.conversation_id();
    let catalogue = runtime.registry();
    let host = harness.clone();
    let _ = runtime
        .commit(
            move |tx, current| {
                Box::pin(async move {
                    let task_id = current.id;
                    let child = host
                        .store
                        .create_task(
                            &catalogue,
                            tx,
                            conversation,
                            TaskDraft {
                                kind: TOOL_TASK_NAME,
                                input: json!({
                                    "kind": "model",
                                    "assistant": assistant.as_i64(),
                                    "callId": next,
                                }),
                                owner: Some(task_id),
                                background: false,
                            },
                        )
                        .await
                        .map_err(TaskRuntimeError::Invalid)?;
                    let mut live = load_live_in(&host, tx, conversation)?;
                    if let Some(slots) = live.tools.as_mut() {
                        if let Some(slot) = slots
                            .iter_mut()
                            .find(|slot| slot.progress.call_id == next && slot.task_id.is_none())
                        {
                            slot.task_id = Some(child);
                        }
                    }
                    stage_live_in(&host, tx, conversation, &live)?;
                    let mut round = round;
                    round.push(child);
                    let checkpoint = GenerationCheckpoint::Tools {
                        assistant,
                        tools: round,
                        pending: rest,
                    };
                    Ok(Some(NextTaskState::Waiting {
                        checkpoint: checkpoint_value(&checkpoint),
                        on: vec![child],
                        policy: JoinPolicy::AllSettled,
                    }))
                })
            },
            context,
        )
        .await;
}

/// The round's tools are terminal: apply their controls, append a `handoff`'s
/// reset, and then end the run at the final boundary (`terminate`), end it at a
/// queued reset, or hand it to the next generation at the `postTools` boundary
/// — in the handoff's new context when there is one (spec §8.5).
pub(crate) async fn finish_tool_round(
    harness: &Arc<GenerationHarness>,
    runtime: &TaskRuntime,
    assistant: EntryId,
    round: Vec<TaskId>,
    context: DurableContext,
) {
    let conversation = runtime.conversation_id();
    let now = runtime.now().unwrap_or(0);
    let settings = (harness.settings)();

    let outcomes = match runtime.outcomes(&round).await {
        Ok(outcomes) => outcomes,
        Err(error) => {
            return fault(format!(
                "finish_tool_round could not read the tool outcomes: {error}"
            ))
        }
    };
    let controls: Vec<Option<ToolControl>> = outcomes
        .iter()
        .map(|outcome| {
            harness
                .tools
                .as_ref()
                .and_then(|tools| tools.control(outcome))
        })
        .collect();

    let slots = harness
        .store
        .document(conversation, DocumentKind::Live)
        .await
        .map(|document| live_from_object(&document).tools.unwrap_or_default())
        .unwrap_or_default();
    let results: Vec<EntryId> = slots.iter().filter_map(|slot| slot.entry).collect();
    harness.hooks.after_tools(assistant, results).await;

    let control_of = |task: TaskId| {
        round
            .iter()
            .position(|candidate| *candidate == task)
            .and_then(|index| controls.get(index).cloned().flatten())
    };
    // Every call of the round, including those answered without a task, must
    // ask to terminate.
    let terminate = !slots.is_empty()
        && slots.iter().all(|slot| {
            slot.task_id
                .and_then(control_of)
                .map(|control| control.terminate)
                .unwrap_or(false)
        });
    let added: Vec<String> = controls
        .iter()
        .flatten()
        .flat_map(|control| control.add_tools.clone())
        .collect();
    // The last handoff in call order wins.
    let handoff = controls
        .iter()
        .flatten()
        .filter_map(|control| control.handoff.clone())
        .next_back();

    let host = harness.clone();
    let catalogue = runtime.registry();
    let _ = runtime
        .commit(
            move |tx, current| {
                Box::pin(async move {
                    // Read the boundary's active-range start inside the commit
                    // (upstream `tx.latestHeadMarker`) so it matches the
                    // revision this commit is staged against.
                    let head = tx.latest_head(conversation).await?;
                    let task_id = current.id;
                    let head = match handoff {
                        Some(content) => {
                            let draft = EntryDraft {
                                kind: "pi.reset".to_owned(),
                                model: Some(vec![json!({
                                    "role": "user",
                                    "content": content,
                                    "timestamp": now,
                                })]),
                                head: Some(HeadTarget::SelfEntry),
                                ..EntryDraft::default()
                            };
                            let reset = host
                                .store
                                .append_entry(tx, conversation, draft, task_id)
                                .await
                                .map_err(TaskRuntimeError::Invalid)?;
                            Some(reset.id)
                        }
                        None => head,
                    };
                    if !added.is_empty() {
                        if let Some(tools) = &host.tools {
                            tools
                                .add_tools(tx, conversation, &added)
                                .await
                                .map_err(TaskRuntimeError::Invalid)?;
                        }
                    }
                    let at = if terminate {
                        Boundary::Final
                    } else {
                        Boundary::PostTools
                    };
                    let boundary = apply_boundary(
                        &host,
                        tx,
                        BoundaryPlacement {
                            conversation,
                            settings: &settings,
                            at,
                            head,
                            now,
                            by_task: task_id,
                        },
                    )
                    .await?;
                    let outcome = TaskOutcome::Completed {
                        result: json!({ "entryId": assistant }),
                    };
                    if terminate {
                        end_run_in(
                            &host,
                            tx,
                            conversation,
                            task_id,
                            &RunSettlement::Done { answer: assistant },
                        )
                        .await?;
                        if !boundary.users.is_empty() {
                            start_run_in(&host, &catalogue, tx, conversation, &boundary.users)
                                .await?;
                        }
                    } else if boundary.reset {
                        // The queued reset cut the run's context before an
                        // answer.
                        end_run_in(
                            &host,
                            tx,
                            conversation,
                            task_id,
                            &RunSettlement::Unanswered {
                                reason: REASON_RESET.to_owned(),
                                detail: None,
                            },
                        )
                        .await?;
                        if !boundary.users.is_empty() {
                            start_run_in(&host, &catalogue, tx, conversation, &boundary.users)
                                .await?;
                        }
                    } else {
                        let next = host
                            .store
                            .create_task(
                                &catalogue,
                                tx,
                                conversation,
                                TaskDraft {
                                    kind: GENERATION_TASK_NAME,
                                    input: json!({}),
                                    owner: None,
                                    background: false,
                                },
                            )
                            .await
                            .map_err(TaskRuntimeError::Invalid)?;
                        let mut live = load_live_in(&host, tx, conversation)?;
                        live.tools = None;
                        live.nested_tools = None;
                        if let Some(run) = live.run.as_mut() {
                            if run.task_id == task_id {
                                run.inputs.extend(boundary.users.iter().copied());
                                run.task_id = next;
                            }
                        }
                        stage_live_in(&host, tx, conversation, &live)?;
                    }
                    Ok(Some(NextTaskState::Terminal { outcome }))
                })
            },
            context,
        )
        .await;
}

// ─── abort ──────────────────────────────────────────────────────────────────

pub(crate) async fn abort(
    harness: &Arc<GenerationHarness>,
    task: &RunningTask,
    runtime: &TaskRuntime,
    context: DurableContext,
) {
    let checkpoint = checkpoint_of(task);
    let conversation = runtime.conversation_id();

    if let GenerationCheckpoint::Poll {
        model: reference,
        handle,
        ..
    } = &checkpoint
    {
        if let (Some(model), Some(deferred)) = (
            harness
                .models
                .get_model(&reference.provider, &reference.model_id),
            harness.models.deferred(),
        ) {
            if let Err(error) = deferred.cancel(&model, handle).await {
                let _ = runtime.report(format!("deferred cancel failed: {error}"));
            }
        }
    }

    // Runs after the round's tool tasks are terminal; calls never started get
    // `aborted` results (spec §8.5).
    let unstarted = match &checkpoint {
        GenerationCheckpoint::Tools {
            assistant, pending, ..
        } if !pending.is_empty() => read_calls(harness, *assistant, pending).await,
        _ => Vec::new(),
    };

    let now = runtime.now().unwrap_or(0);
    let host = harness.clone();
    let partial_fault = Arc::new(Mutex::new(None::<String>));
    let fault_slot = partial_fault.clone();
    let _ = runtime
        .commit(
            move |tx, current| {
                Box::pin(async move {
                    let task_id = current.id;
                    let mut live = load_live_in(&host, tx, conversation)?;
                    convert_partial_in(&host, tx, conversation, task_id, &mut live, &fault_slot)
                        .await?;
                    if let Some(tools) = &host.tools {
                        for call in &unstarted {
                            tools
                                .append_error(
                                    tx,
                                    conversation,
                                    call,
                                    "aborted",
                                    &format!("Tool {} was aborted", call.name),
                                    now,
                                )
                                .await
                                .map_err(TaskRuntimeError::Invalid)?;
                        }
                    }
                    end_run_in(
                        &host,
                        tx,
                        conversation,
                        task_id,
                        &RunSettlement::Unanswered {
                            reason: "aborted".to_owned(),
                            detail: None,
                        },
                    )
                    .await?;
                    Ok(Some(NextTaskState::Terminal {
                        outcome: TaskOutcome::Aborted {
                            reason: Some("aborted".to_owned()),
                            result: None,
                        },
                    }))
                })
            },
            context,
        )
        .await;
    let unreadable = partial_fault
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .take();
    if let Some(message) = unreadable {
        fault(message);
    }
}

/// The calls `call_ids` of the assistant entry, in the given order.
pub(crate) async fn read_calls(
    harness: &Arc<GenerationHarness>,
    assistant: EntryId,
    call_ids: &[String],
) -> Vec<ToolCall> {
    let Ok(Some(record)) = harness.store.entry(assistant).await else {
        return Vec::new();
    };
    let Some(message) = record
        .model
        .as_deref()
        .and_then(|model| model.first())
        .and_then(|value| <AssistantMessage as serde::Deserialize>::deserialize(value).ok())
    else {
        return Vec::new();
    };
    let calls: Vec<ToolCall> = message
        .content
        .iter()
        .filter_map(|content| match content {
            ContentBlock::ToolCall(call) => Some(call.clone()),
            _ => None,
        })
        .collect();
    call_ids
        .iter()
        .filter_map(|id| calls.iter().find(|call| &call.id == id).cloned())
        .collect()
}
