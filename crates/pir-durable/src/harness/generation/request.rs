use super::*;

// ─── request ────────────────────────────────────────────────────────────────

/// What classification needs from the request that produced a message.
pub(crate) struct Request {
    pub(crate) attempt: i64,
    pub(crate) compacted: Option<TaskId>,
    pub(crate) model: ModelRef,
    pub(crate) cutoff: EntryId,
    /// Committed model context through `cutoff`, when the phase already
    /// derived it.
    pub(crate) messages: Option<Vec<Message>>,
    /// Set when the message came from polling, so a still deferred result polls
    /// strictly later.
    pub(crate) poll_at: Option<i64>,
}

pub(crate) async fn request(
    harness: &Arc<GenerationHarness>,
    task: &RunningTask,
    runtime: &TaskRuntime,
    context: DurableContext,
) {
    let GenerationCheckpoint::Request {
        attempt,
        compacted,
        model: reference,
        thinking_level,
        stream_options,
        cutoff,
    } = checkpoint_of(task)
    else {
        return;
    };
    let conversation = runtime.conversation_id();

    // Convert an interrupted partial and open the new attempt.
    {
        let host = harness.clone();
        let partial_fault = Arc::new(Mutex::new(None::<String>));
        let fault_slot = partial_fault.clone();
        let opened = runtime
            .commit(
                move |tx, current| {
                    Box::pin(async move {
                        let mut live = load_live_in(&host, tx, conversation)?;
                        convert_partial_in(
                            &host,
                            tx,
                            conversation,
                            current.id,
                            &mut live,
                            &fault_slot,
                        )
                        .await?;
                        live.generation = Some(GenerationState {
                            attempt,
                            message: None,
                            retry: None,
                            deferred: None,
                        });
                        stage_live_in(&host, tx, conversation, &live)?;
                        Ok(None)
                    })
                },
                context.clone(),
            )
            .await;
        let unreadable = partial_fault
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .take();
        if let Some(message) = unreadable {
            return fault(message);
        }
        if let Err(error) = opened {
            if error.releases_task() {
                return;
            }
            return fault(format!(
                "request could not open the generation attempt: {error}"
            ));
        }
    }

    let Some(model) = harness
        .models
        .get_model(&reference.provider, &reference.model_id)
    else {
        return fail_no_model(harness, runtime, Some(reference), context).await;
    };

    let view = match harness.store.context(conversation, Some(cutoff)).await {
        Ok(view) => view,
        Err(error) => return fault(format!("request could not read the context: {error}")),
    };
    let mut messages = view.messages.to_vec();
    if let Some(replaced) = harness.hooks.before_request(messages.clone()).await {
        messages = replaced;
    }

    let session_id =
        match ensure_provider_session_id(harness, runtime, conversation, context.clone()).await {
            Ok(session_id) => session_id,
            Err(error) => {
                return fault(format!(
                    "the provider session id could not be resolved: {error}"
                ))
            }
        };
    let options = stream_options_for(&stream_options, thinking_level, session_id, runtime);

    let Some(message) = stream_response(
        harness, runtime, &model, messages, options, attempt, &context,
    )
    .await
    else {
        // The invocation was aborted mid-stream; the abort invocation (or the
        // reopened run) handles the committed state.
        return;
    };

    let request = Request {
        attempt,
        compacted,
        model: reference,
        cutoff,
        messages: Some(view.messages.into_vec()),
        poll_at: None,
    };
    classify(harness, runtime, request, message, context).await;
}

/// Build `StreamOptions` from the pinned conversation options.
pub(crate) fn stream_options_for(
    options: &ConversationStreamOptions,
    thinking_level: ThinkingLevel,
    session_id: String,
    runtime: &TaskRuntime,
) -> StreamOptions {
    StreamOptions {
        signal: Some((*runtime.signal()).clone()),
        timeout_ms: options.timeout_ms,
        max_retries: options.max_retries,
        max_retry_delay_ms: options.max_retry_delay_ms,
        headers: options.headers.clone(),
        metadata: options.metadata.as_ref().map(|metadata| {
            metadata
                .iter()
                .map(|(key, value)| (key.clone(), value.clone()))
                .collect()
        }),
        cache_retention: options.cache_retention,
        session_id: Some(session_id),
        reasoning: if thinking_level == ThinkingLevel::Off {
            None
        } else {
            Some(thinking_level)
        },
        ..StreamOptions::default()
    }
}

/// `ensureProviderSessionId`: read the provider identity, minting and staging
/// one when the conversation has none.
pub(crate) async fn ensure_provider_session_id(
    harness: &Arc<GenerationHarness>,
    runtime: &TaskRuntime,
    conversation: ConversationId,
    context: DurableContext,
) -> Result<String, String> {
    let document = harness
        .store
        .document(conversation, DocumentKind::Provider)
        .await?;
    if let Some(id) = document.get("sessionId").and_then(Value::as_str) {
        return Ok(id.to_owned());
    }
    let minted = uuid::Uuid::new_v4().to_string();
    let staged = minted.clone();
    let host = harness.clone();
    runtime
        .commit(
            move |tx, _current| {
                Box::pin(async move {
                    let mut document = host
                        .store
                        .document_in(tx, conversation, DocumentKind::Provider)
                        .map_err(TaskRuntimeError::Invalid)?;
                    if document.get("sessionId").and_then(Value::as_str).is_some() {
                        // First writer wins; this attempt keeps the value it
                        // read before the commit.
                        return Ok(None);
                    }
                    document.insert("sessionId".to_owned(), Value::String(staged));
                    host.store
                        .stage_document(tx, conversation, DocumentKind::Provider, document)
                        .map_err(TaskRuntimeError::Invalid)?;
                    Ok(None)
                })
            },
            context,
        )
        .await
        .map_err(|error| error.to_string())?;
    Ok(minted)
}

/// Stream one request and return the terminal message.
///
/// Partials commit at most every `progress.partial_interval_ms`, one flush at a
/// time, deferred (`PROGRESS_COMMIT` semantics): watches see each at once and
/// storage receives them together, at the next commit that reads or writes
/// `pi.live`, at close, or at the session's deferred deadline. The throttle
/// stops before the caller's classification commit, and because every flush is
/// awaited inline there is never a detached commit to wait for.
///
/// A commit appends what text and thinking grew by and applies the argument
/// changes since the last one ([`PartialChanges`]), so its cost follows the new
/// text, not the strings' length.
///
/// `None` means the invocation was aborted mid-stream.
pub(crate) async fn stream_response(
    harness: &Arc<GenerationHarness>,
    runtime: &TaskRuntime,
    model: &Model,
    messages: Vec<Message>,
    options: StreamOptions,
    attempt: i64,
    context: &DurableContext,
) -> Option<AssistantMessage> {
    let interval = (harness.settings)().progress.partial_interval_ms.max(1);
    let events = harness.models.stream(
        model,
        Arc::new(ApiContext {
            system_prompt: None,
            messages,
            tools: None,
        }),
        options,
    );
    let mut stream = Box::pin(events.clone().fuse());
    let mut next_flush = tokio::time::Instant::now() + Duration::from_millis(interval);
    // The latest cumulative snapshot, held by `Arc`: provider events each own
    // one, so a flush needs no copy of its own.
    let mut pending: Option<Arc<AssistantMessage>> = None;
    let mut terminal: Option<AssistantMessage> = None;
    let changes = Arc::new(Mutex::new(PartialChanges::new()));

    loop {
        tokio::select! {
            biased;
            event = stream.next() => {
                match event {
                    None => break,
                    Some(AssistantMessageEvent::Done { message, .. })
                    | Some(AssistantMessageEvent::Error { error: message, .. }) => {
                        terminal = Some(message);
                        break;
                    }
                    Some(event) => {
                        // A partial without content, such as the opening
                        // `start` event, shows nothing; a deferred response
                        // never gets past it, so it never leaves a partial.
                        if let Some(partial) = event_partial(&event) {
                            if !partial.content.is_empty() {
                                changes
                                    .lock()
                                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                                    .observe(&event);
                                pending = Some(Arc::clone(partial));
                            }
                        }
                    }
                }
            }
            _ = tokio::time::sleep_until(next_flush) => {
                if let Some(partial) = pending.take() {
                    if runtime.signal().is_aborted() {
                        return None;
                    }
                    // A rejected commit (the invocation ended) stops the
                    // throttle; a storage/invariant failure is a real phase
                    // fault, not something the next flush should hide.
                    if let Err(error) = commit_partial(
                        harness,
                        runtime,
                        attempt,
                        changes.clone(),
                        partial.as_ref(),
                        context,
                    )
                    .await
                    {
                        if error.releases_task() {
                            return None;
                        }
                        fault(format!("partial commit failed: {error}"));
                    }
                }
                next_flush = tokio::time::Instant::now() + Duration::from_millis(interval);
            }
        }
    }

    // Stop the throttle: the last pending partial is dropped (the terminal
    // message supersedes it) and nothing is in flight.
    if let Some(message) = terminal {
        return Some(message);
    }
    match events.result().await {
        Some(message) => Some((*message).clone()),
        None if runtime.signal().is_aborted() => None,
        // A provider that ends its stream without a terminal event breaks the
        // contract; the phase throws, and the scheduler settles `faulted`.
        None => panic!(
            "the provider stream for {}/{} ended without a terminal event",
            model.provider, model.id
        ),
    }
}

/// Commit one throttled partial into `pi.live.generation.message`.
///
/// Deferred: the partial is adopted in memory and published, and storage
/// receives it together with the next commit that reads or writes `pi.live`
/// (the terminal classification commit, for one), at close, or at the session's
/// deferred deadline.
pub(crate) async fn commit_partial(
    harness: &Arc<GenerationHarness>,
    runtime: &TaskRuntime,
    attempt: i64,
    changes: Arc<Mutex<PartialChanges>>,
    partial: &AssistantMessage,
    context: &DurableContext,
) -> Result<(), TaskRuntimeError> {
    let host = harness.clone();
    let conversation = runtime.conversation_id();
    // The first flush (or a lost base) serializes the accumulated message
    // once. Later flushes start from the last COMMITTED
    // `pi.live.generation.message` and append only the deltas: serializing the
    // whole partial every `partial_interval_ms` made a long reply O(n²).
    let needs_full = changes
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .needs_full_snapshot();
    let full_message = if needs_full {
        match serde_json::to_value(partial) {
            Ok(Value::Object(message)) => Some(message),
            _ => return Ok(()),
        }
    } else {
        None
    };
    // Only the scalar fields that can move during one stream; the content and
    // the stable identity fields are already in the committed base.
    let scalars = partial_scalars(partial);
    let taken_slot: Arc<Mutex<Option<PartialCommit>>> = Arc::new(Mutex::new(None));
    let applied = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let taken_slot_for_commit = Arc::clone(&taken_slot);
    let applied_for_commit = Arc::clone(&applied);
    let changes_for_commit = changes.clone();
    let result = runtime
        .commit_with_options(
            move |tx, _current| {
                let changes = changes_for_commit.clone();
                let taken_slot = Arc::clone(&taken_slot_for_commit);
                let applied = Arc::clone(&applied_for_commit);
                let mut full_message = full_message;
                let scalars = scalars.clone();
                Box::pin(async move {
                    // A flush only changes `generation.attempt` and
                    // `generation.message`. Reading the draft and writing those
                    // keys leaves every other field of `pi.live` untouched;
                    // decoding and re-encoding the whole document would copy
                    // the rest of it on every throttled flush.
                    let mut live = host
                        .store
                        .document_in(tx, conversation, DocumentKind::Live)
                        .map_err(TaskRuntimeError::Invalid)?;
                    let generation = live
                        .entry("generation".to_owned())
                        .or_insert_with(|| Value::Object(JsonObject::new()));
                    // A malformed slot reads as an absent generation, the same
                    // fallback `live_from_object` applies.
                    if !generation.is_object() {
                        *generation = Value::Object(JsonObject::new());
                    }
                    if let Some(generation) = generation.as_object_mut() {
                        generation.insert("attempt".to_owned(), Value::from(attempt));
                        let committed_blocks = generation
                            .get("message")
                            .and_then(|message| message.get("content"))
                            .and_then(Value::as_array)
                            .map(Vec::len)
                            .unwrap_or(0);
                        let mut changes = changes
                            .lock()
                            .unwrap_or_else(std::sync::PoisonError::into_inner);
                        let base = match full_message.take() {
                            // First flush / lost base: the serialized partial
                            // is the authoritative message.
                            Some(message) => Some(message),
                            // Incremental flush: the committed message is the
                            // base; apply the pending text and scalar updates
                            // to it in O(delta). The slot itself MUST stay in
                            // place: `take` clears the tool-call arguments in
                            // this clone and plans `Keep` for them, which only
                            // preserves the committed arguments when
                            // `assign_json_with_plan` sees the existing slot.
                            None => match generation.get("message").cloned() {
                                Some(Value::Object(mut message)) => {
                                    changes.apply_pending_to_message(&mut message);
                                    apply_partial_scalars(&mut message, &scalars);
                                    Some(message)
                                }
                                _ => {
                                    // Another writer reset the document slot;
                                    // take one full snapshot on the next flush.
                                    changes.invalidate_base();
                                    None
                                }
                            },
                        };
                        if let Some(mut message) = base {
                            let taken = changes.take(&mut message);
                            changes.commit(generation, message, &taken, committed_blocks);
                            applied.store(true, std::sync::atomic::Ordering::SeqCst);
                            *taken_slot
                                .lock()
                                .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(taken);
                        }
                    }
                    host.store
                        .stage_document(tx, conversation, DocumentKind::Live, live)
                        .map_err(TaskRuntimeError::Invalid)?;
                    Ok(None)
                })
            },
            context.clone(),
            CommitOptions::deferred(),
        )
        .await;
    if result.is_err() {
        if let Some(taken) = taken_slot
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .take()
        {
            changes
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .restore(&taken);
        }
    } else if applied.load(std::sync::atomic::Ordering::SeqCst) {
        changes
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .mark_base_committed();
    }
    result
}

/// The scalar fields of a partial that can change while the stream runs. Content
/// and the stable identity fields are already in the committed message base;
/// terminal classification writes the complete message.
pub(crate) fn partial_scalars(partial: &AssistantMessage) -> JsonObject {
    let mut scalars = JsonObject::new();
    if let Ok(usage) = serde_json::to_value(partial.usage) {
        scalars.insert("usage".to_owned(), usage);
    }
    if let Ok(stop_reason) = serde_json::to_value(partial.stop_reason) {
        scalars.insert("stopReason".to_owned(), stop_reason);
    }
    scalars.insert("timestamp".to_owned(), Value::from(partial.timestamp));
    for (key, value) in [
        ("responseModel", partial.response_model.as_ref()),
        ("responseId", partial.response_id.as_ref()),
    ] {
        match value {
            Some(value) => {
                scalars.insert(key.to_owned(), Value::String(value.clone()));
            }
            None => {
                scalars.insert(key.to_owned(), Value::Null);
            }
        }
    }
    scalars
}

/// Overwrite the scalar slots of a committed partial message.
pub(crate) fn apply_partial_scalars(message: &mut JsonObject, scalars: &JsonObject) {
    for (key, value) in scalars {
        if value.is_null() {
            message.remove(key);
        } else {
            message.insert(key.clone(), value.clone());
        }
    }
}

/// The cumulative partial snapshot of one non-terminal event.
pub(crate) fn event_partial(event: &AssistantMessageEvent) -> Option<&Arc<AssistantMessage>> {
    match event {
        AssistantMessageEvent::Start { partial }
        | AssistantMessageEvent::TextStart { partial, .. }
        | AssistantMessageEvent::TextDelta { partial, .. }
        | AssistantMessageEvent::TextEnd { partial, .. }
        | AssistantMessageEvent::ThinkingStart { partial, .. }
        | AssistantMessageEvent::ThinkingDelta { partial, .. }
        | AssistantMessageEvent::ThinkingEnd { partial, .. }
        | AssistantMessageEvent::ToolCallStart { partial, .. }
        | AssistantMessageEvent::ToolCallDelta { partial, .. }
        | AssistantMessageEvent::ToolCallEnd { partial, .. } => Some(partial),
        AssistantMessageEvent::Done { .. } | AssistantMessageEvent::Error { .. } => None,
    }
}

// ─── classify ───────────────────────────────────────────────────────────────

/// Classify a terminal provider message in one commit that also clears the
/// partial (upstream `classify`).
pub(crate) async fn classify(
    harness: &Arc<GenerationHarness>,
    runtime: &TaskRuntime,
    request: Request,
    message: AssistantMessage,
    context: DurableContext,
) {
    // An abort mark or close: the abort invocation or the reopened run handles
    // the committed state.
    if runtime.signal().is_aborted() {
        return;
    }
    let conversation = runtime.conversation_id();
    let now = runtime.now().unwrap_or(0);

    if message.stop_reason == StopReason::Deferred {
        if let Some(handle) = message.deferred.as_deref().cloned() {
            let poll_at = std::cmp::max(
                now + handle
                    .poll_after_ms
                    .map(|value| value as i64)
                    .unwrap_or(DEFAULT_POLL_AFTER_MS),
                request.poll_at.map(|at| at + 1).unwrap_or(i64::MIN),
            );
            let attempt = request.attempt;
            let checkpoint = GenerationCheckpoint::Poll {
                attempt,
                compacted: request.compacted,
                model: request.model.clone(),
                cutoff: request.cutoff,
                handle,
                poll_at,
            };
            let host = harness.clone();
            let stored = runtime
                .commit(
                    move |tx, _current| {
                        Box::pin(async move {
                            let mut live = load_live_in(&host, tx, conversation)?;
                            live.generation = Some(GenerationState {
                                attempt,
                                message: None,
                                retry: None,
                                deferred: Some(DeferredStatus { poll_at }),
                            });
                            stage_live_in(&host, tx, conversation, &live)?;
                            Ok(Some(NextTaskState::Sleeping {
                                checkpoint: checkpoint_value(&checkpoint),
                                until: poll_at,
                            }))
                        })
                    },
                    context,
                )
                .await;
            if let Err(error) = stored {
                if !error.releases_task() {
                    fault(format!("deferred checkpoint commit failed: {error}"));
                }
            }
            return;
        }
    }

    harness.hooks.after_response(&message).await;

    let calls: Vec<ToolCall> = message
        .content
        .iter()
        .filter_map(|content| match content {
            ContentBlock::ToolCall(call) => Some(call.clone()),
            _ => None,
        })
        .collect();
    if message.stop_reason == StopReason::ToolUse && !calls.is_empty() {
        return start_tool_round(harness, runtime, request, message, calls, context).await;
    }
    if matches!(
        message.stop_reason,
        StopReason::Stop | StopReason::Length | StopReason::ToolUse
    ) {
        return answer(harness, runtime, message, context).await;
    }

    // The retry and compaction policies govern the next attempt, so they are
    // read now rather than pinned at preparation.
    let settings = (harness.settings)();
    let Some(model) = harness
        .models
        .get_model(&request.model.provider, &request.model.model_id)
    else {
        return fail_no_model(harness, runtime, Some(request.model), context).await;
    };
    let overflow = message.stop_reason == StopReason::Error
        && is_context_overflow(&message, Some(model.context_window));

    if overflow && request.compacted.is_none() {
        let policy = compaction::compaction_policy(&settings, &request.model);
        if policy.enabled {
            if let Ok(view) = harness
                .store
                .context(conversation, Some(request.cutoff))
                .await
            {
                if compaction::overflow_compaction(&view, &policy) {
                    let text = message
                        .error_message
                        .clone()
                        .unwrap_or_else(|| "Context overflow".to_owned());
                    return start_overflow_compaction(
                        harness, runtime, request, message, text, context,
                    )
                    .await;
                }
            }
        }
    }

    let retry_policy = &settings.retry;
    // An overflow is never retried: only a compaction can make the next request
    // fit.
    let retry = message.stop_reason == StopReason::Error
        && !overflow
        && is_retryable_assistant_error(&message)
        && retry_policy.enabled
        && request.attempt <= retry_policy.max_retries as i64;
    let until = if retry {
        now + retry_delay_ms(
            retry_policy.base_delay_ms,
            request.attempt.max(1) as u64,
            Some(retry_policy.max_agent_delay_ms),
        ) as i64
    } else {
        0
    };
    let text = message.error_message.clone().unwrap_or_else(|| {
        format!(
            "Model response ended with stop reason {}",
            message.stop_reason
        )
    });

    let host = harness.clone();
    let catalogue = runtime.registry();
    let classified = runtime
        .commit(
            move |tx, current| {
                Box::pin(async move {
                    // Read inside the commit so the boundary is taken from the
                    // revision this commit is staged against (upstream
                    // `tx.latestHeadMarker`), never a stale pre-commit cut.
                    // The session line attaches the backend to every commit, so
                    // this read is authoritative and no pre-read fallback is
                    // kept: a head committed between the phase and this commit
                    // must not be missed.
                    let head = tx.latest_head(conversation).await?;
                    let task_id = current.id;
                    append_assistant_in(&host, tx, conversation, &message, task_id).await?;
                    if retry {
                        let mut live = load_live_in(&host, tx, conversation)?;
                        live.generation = Some(GenerationState {
                            attempt: request.attempt,
                            message: None,
                            retry: Some(RetryStatus {
                                at: until,
                                error: message.error_message.clone().unwrap_or_default(),
                            }),
                            deferred: None,
                        });
                        stage_live_in(&host, tx, conversation, &live)?;
                        let checkpoint = GenerationCheckpoint::Retry {
                            attempt: request.attempt,
                            compacted: request.compacted,
                            until,
                        };
                        return Ok(Some(NextTaskState::Sleeping {
                            checkpoint: checkpoint_value(&checkpoint),
                            until,
                        }));
                    }
                    end_failed_run_in(
                        &host,
                        &catalogue,
                        tx,
                        FailedRun {
                            conversation,
                            task_id,
                            settlement: &RunSettlement::Unanswered {
                                reason: "model_error".to_owned(),
                                detail: Some(Value::String(text.clone())),
                            },
                            policy: settings.after_failed_run,
                            head,
                            boundary_head: None,
                        },
                    )
                    .await?;
                    Ok(Some(NextTaskState::Terminal {
                        outcome: TaskOutcome::Failed {
                            error: TaskOutcomeError {
                                message: text,
                                detail: Some(json!({ "reason": "model_error" })),
                            },
                            result: None,
                        },
                    }))
                })
            },
            context,
        )
        .await;
    if let Err(error) = classified {
        if !error.releases_task() {
            fault(format!("model error classification commit failed: {error}"));
        }
    }
}

/// Append the overflowing answer and start a blocking overflow compaction.
pub(crate) async fn start_overflow_compaction(
    harness: &Arc<GenerationHarness>,
    runtime: &TaskRuntime,
    request: Request,
    message: AssistantMessage,
    text: String,
    context: DurableContext,
) {
    let conversation = runtime.conversation_id();
    let catalogue = runtime.registry();
    let host = harness.clone();
    let attempt = request.attempt;
    let started = runtime
        .commit(
            move |tx, current| {
                Box::pin(async move {
                    append_assistant_in(&host, tx, conversation, &message, current.id).await?;
                    let mut live = load_live_in(&host, tx, conversation)?;
                    live.generation = None;
                    stage_live_in(&host, tx, conversation, &live)?;
                    let child = match &host.compaction {
                        Some(compaction) => compaction
                            .create(
                                &catalogue,
                                tx,
                                conversation,
                                CompactionReason::Overflow,
                                Some(current.id),
                            )
                            .await
                            .map_err(TaskRuntimeError::Invalid)?,
                        None => {
                            return Err(TaskRuntimeError::Invalid(
                                "the compaction seam is not wired".to_owned(),
                            ))
                        }
                    };
                    let checkpoint = GenerationCheckpoint::Prepare {
                        attempt,
                        compacted: Some(child),
                        overflow: Some(text),
                        threshold: None,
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
    if let Err(error) = started {
        if !error.releases_task() {
            fault(format!("overflow compaction commit failed: {error}"));
        }
    }
}
