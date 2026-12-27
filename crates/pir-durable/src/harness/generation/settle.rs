use super::*;

// ─── failure ends ───────────────────────────────────────────────────────────

/// Settle the run's inputs `unanswered` with `no_model` and fail.
pub(crate) async fn fail_no_model(
    harness: &Arc<GenerationHarness>,
    runtime: &TaskRuntime,
    reference: Option<ModelRef>,
    context: DurableContext,
) {
    let message = match reference {
        None => "No model is configured".to_owned(),
        Some(reference) => format!(
            "Model {}/{} is not available",
            reference.provider, reference.model_id
        ),
    };
    fail_run(
        harness,
        runtime,
        "no_model",
        Value::String(message.clone()),
        message,
        context,
    )
    .await;
}

/// Settle the run's inputs `unanswered` with `model_error` and fail.
pub(crate) async fn fail_model_error(
    harness: &Arc<GenerationHarness>,
    runtime: &TaskRuntime,
    text: String,
    context: DurableContext,
) {
    fail_run(
        harness,
        runtime,
        "model_error",
        Value::String(text.clone()),
        text,
        context,
    )
    .await;
}

/// End a failed run and settle its inputs (upstream `failModelError`).
pub(crate) async fn fail_run(
    harness: &Arc<GenerationHarness>,
    runtime: &TaskRuntime,
    reason: &'static str,
    detail: Value,
    message: String,
    context: DurableContext,
) {
    let conversation = runtime.conversation_id();
    let settings = (harness.settings)();
    let host = harness.clone();
    let catalogue = runtime.registry();
    let settlement = RunSettlement::Unanswered {
        reason: reason.to_owned(),
        detail: Some(detail),
    };
    let _ = runtime
        .commit(
            move |tx, current| {
                Box::pin(async move {
                    // The final boundary selects queued inputs against the
                    // active-range start, so read it from the revision this
                    // commit is staged against (upstream
                    // `tx.latestHeadMarker`); a head committed between the
                    // failed phase and this commit must not be missed.
                    let head = tx.latest_head(conversation).await?;
                    end_failed_run_in(
                        &host,
                        &catalogue,
                        tx,
                        FailedRun {
                            conversation,
                            task_id: current.id,
                            settlement: &settlement,
                            policy: settings.after_failed_run,
                            head,
                            boundary_head: None,
                        },
                    )
                    .await?;
                    Ok(Some(NextTaskState::Terminal {
                        outcome: TaskOutcome::Failed {
                            error: TaskOutcomeError {
                                message,
                                detail: Some(json!({ "reason": reason })),
                            },
                            result: None,
                        },
                    }))
                })
            },
            context,
        )
        .await;
}

/// One failed run's settlement inputs.
pub(crate) struct FailedRun<'a> {
    pub(crate) conversation: ConversationId,
    pub(crate) task_id: TaskId,
    pub(crate) settlement: &'a RunSettlement,
    pub(crate) policy: AfterFailedRun,
    pub(crate) head: Option<EntryId>,
    pub(crate) boundary_head: Option<EntryId>,
}

/// End a failed run, settling its inputs, and do with the inputs queued behind
/// it what `after_failed_run` says (spec §6).
pub(crate) async fn end_failed_run_in(
    harness: &Arc<GenerationHarness>,
    catalogue: &TaskCatalogue,
    tx: &mut Transaction,
    run: FailedRun<'_>,
) -> Result<(), TaskRuntimeError> {
    let FailedRun {
        conversation,
        task_id,
        settlement,
        policy,
        head,
        boundary_head,
    } = run;
    end_run_in(harness, tx, conversation, task_id, settlement).await?;
    if policy == AfterFailedRun::Withdraw {
        let mut inbox = load_inbox_in(harness, tx, conversation)?;
        for id in inbox::withdraw_inputs(&mut inbox) {
            tx.stage_submission_change(
                id,
                SubmissionChange::Unanswered {
                    reason: crate::harness::submissions::REASON_RUN_FAILED.to_owned(),
                    detail: None,
                },
            );
        }
        stage_inbox_in(harness, tx, conversation, &inbox)?;
    }
    if policy == AfterFailedRun::Continue {
        let settings = (harness.settings)();
        let boundary = apply_boundary(
            harness,
            tx,
            BoundaryPlacement {
                conversation,
                settings: &settings,
                at: Boundary::Final,
                head: boundary_head.or(head),
                now: harness_epoch_ms(),
                by_task: task_id,
            },
        )
        .await?;
        if !boundary.users.is_empty() {
            start_run_in(harness, catalogue, tx, conversation, &boundary.users).await?;
        }
    }
    Ok(())
}

/// Epoch milliseconds for a boundary placed inside a commit.
///
/// The runtime clock is not reachable from inside a transaction; boundary
/// placement stamps entry timestamps, for which the process clock is
/// equivalent.
pub(crate) fn harness_epoch_ms() -> i64 {
    pir_ai_types::util::now_ms() as i64
}

/// How a run's inputs settle.
#[derive(Clone, Debug, PartialEq)]
pub(crate) enum RunSettlement {
    /// The run produced an answer entry.
    Done { answer: EntryId },
    /// A failure or cancellation; the reason and optional detail.
    Unanswered {
        reason: String,
        detail: Option<Value>,
    },
}

impl RunSettlement {
    pub(crate) fn change(&self) -> SubmissionChange {
        match self {
            Self::Done { answer } => SubmissionChange::Done { answer: *answer },
            Self::Unanswered { reason, detail } => SubmissionChange::Unanswered {
                reason: reason.clone(),
                detail: detail.clone(),
            },
        }
    }
}

/// `endRun`: settle the run's inputs and clear the generation presentation.
pub(crate) async fn end_run_in(
    harness: &Arc<GenerationHarness>,
    tx: &mut Transaction,
    conversation: ConversationId,
    task_id: TaskId,
    settlement: &RunSettlement,
) -> Result<(), TaskRuntimeError> {
    let mut live = load_live_in(harness, tx, conversation)?;
    let settles = live.run.as_ref().is_some_and(|run| run.task_id == task_id);
    let run = if settles { live.run.take() } else { None };
    if let Some(run) = run {
        for id in run.inputs {
            tx.stage_submission_change(id, settlement.change());
        }
    }
    live.generation = None;
    live.tools = None;
    live.nested_tools = None;
    stage_live_in(harness, tx, conversation, &live)
}

/// Settle the `pi.live.run` left behind by a scheduler-decided terminal
/// outcome (upstream `settleOutcome`).
///
/// The scheduler calls this inside the commit that writes a
/// `faulted`/`aborted`/`orphaned` task, so a task that never reaches its own
/// terminal commit (a phase fault, a cut-off abort handler, a definition that
/// vanished) cannot leave the conversation permanently busy. Only a
/// `pi.generation` task that owns the live run is settled; the task's own
/// terminal commit (which called `end_run_in`/`fail_run` already) leaves the
/// run absent, making this a no-op.
///
/// Hosts install it through
/// [`TaskSchedulerOptions::settle_outcome`](crate::harness::scheduler::TaskSchedulerOptions::settle_outcome):
///
/// ```ignore
/// let options = TaskSchedulerOptions {
///     settle_outcome: Some(Arc::new(move |tx, record, outcome, catalogue| {
///         let harness = harness.clone();
///         Box::pin(async move {
///             settle_terminal_outcome(&harness, catalogue, tx, record, outcome)
///                 .await
///                 .map_err(|error| StorageError::Invalid(error.to_string()))
///         })
///     })),
///     ..TaskSchedulerOptions::default()
/// };
/// ```
pub async fn settle_terminal_outcome(
    harness: &Arc<GenerationHarness>,
    catalogue: &CatalogueHandle,
    tx: &mut Transaction,
    record: &TaskRecord,
    outcome: &TaskOutcome,
) -> Result<(), TaskRuntimeError> {
    if record.kind != GENERATION_TASK_NAME {
        return Ok(());
    }
    let conversation = record.conversation_id;
    let live = load_live_in(harness, tx, conversation)?;
    if live.run.as_ref().map(|run| run.task_id) != Some(record.id) {
        return Ok(());
    }
    let settlement = match outcome {
        TaskOutcome::Aborted { reason, .. } => RunSettlement::Unanswered {
            reason: reason.clone().unwrap_or_else(|| REASON_ABORTED.to_owned()),
            detail: None,
        },
        TaskOutcome::Failed { error, .. } => RunSettlement::Unanswered {
            reason: REASON_RUN_FAILED.to_owned(),
            detail: Some(json!({ "message": error.message, "detail": error.detail })),
        },
        TaskOutcome::Faulted { error } => RunSettlement::Unanswered {
            reason: REASON_FAULTED.to_owned(),
            detail: Some(json!({ "message": error.message, "detail": error.detail })),
        },
        TaskOutcome::Orphaned { reason } => RunSettlement::Unanswered {
            reason: reason.clone(),
            detail: None,
        },
        TaskOutcome::Completed { .. } => return Ok(()),
    };
    if matches!(outcome, TaskOutcome::Failed { .. }) {
        // `after_failed_run` governs a model failure; abort/fault/orphan
        // ignore it, exactly like a task's own terminal commit.
        let settings = (harness.settings)();
        let head = tx.latest_head(conversation).await?;
        end_failed_run_in(
            harness,
            &catalogue.snapshot(),
            tx,
            FailedRun {
                conversation,
                task_id: record.id,
                settlement: &settlement,
                policy: settings.after_failed_run,
                head,
                boundary_head: None,
            },
        )
        .await?;
    } else {
        end_run_in(harness, tx, conversation, record.id, &settlement).await?;
    }
    Ok(())
}

// ─── boundaries ─────────────────────────────────────────────────────────────

/// What a boundary placed.
pub(crate) struct BoundaryResult {
    pub(crate) users: Vec<SubmissionId>,
    pub(crate) reset: bool,
}

/// The conversation, policy and clock inputs of one boundary placement.
pub(crate) struct BoundaryPlacement<'a> {
    pub(crate) conversation: ConversationId,
    pub(crate) settings: &'a Settings,
    pub(crate) at: Boundary,
    pub(crate) head: Option<EntryId>,
    pub(crate) now: i64,
    pub(crate) by_task: TaskId,
}

/// Place the queued items a boundary selects (upstream `applyBoundary`).
///
/// Reads `pi.inbox` through the transaction (read-your-writes), places every
/// selected write and user item, settles their submissions and stages the
/// inbox without the selected items. `head` is the active range start; a write
/// targeting an entry before it is stale.
pub(crate) async fn apply_boundary(
    harness: &Arc<GenerationHarness>,
    tx: &mut Transaction,
    placement: BoundaryPlacement<'_>,
) -> Result<BoundaryResult, TaskRuntimeError> {
    let BoundaryPlacement {
        conversation,
        settings,
        at,
        head,
        now,
        by_task,
    } = placement;
    let mut inbox = load_inbox_in(harness, tx, conversation)?;
    let selected = inbox::boundary(&inbox, at, settings);
    let reset = inbox::has_queued_reset(&inbox);
    let mut active_range_start = head;
    let mut users: Vec<SubmissionId> = Vec::new();

    for item in &selected {
        let Some(queued) = inbox.items.get(item.index).cloned() else {
            continue;
        };
        match item.kind {
            SelectedKind::Write => {
                let Some(entry) = queued.write_entry().cloned() else {
                    continue;
                };
                if active_range_start.is_some_and(|start| inbox::is_stale_entry(&entry, start)) {
                    tx.stage_submission_change(
                        item.id,
                        SubmissionChange::Unanswered {
                            reason: inbox::REASON_STALE.to_owned(),
                            detail: None,
                        },
                    );
                    continue;
                }
                let draft = entry_draft_from_object(&entry)?;
                let placed_head = draft.head;
                let record = harness
                    .store
                    .append_entry(tx, conversation, draft, by_task)
                    .await
                    .map_err(TaskRuntimeError::Invalid)?;
                match placed_head {
                    Some(HeadTarget::SelfEntry) => active_range_start = Some(record.id),
                    Some(HeadTarget::Entry(id)) => active_range_start = Some(id),
                    None => {}
                }
                tx.stage_submission_change(item.id, SubmissionChange::Placed { entry: record.id });
            }
            SelectedKind::User => {
                let (content, entry) = match &queued {
                    InboxItem::Input { content, entry, .. } => (content.clone(), entry.clone()),
                    InboxItem::Write { .. } => continue,
                };
                let draft = input_draft(content, entry, now);
                let record = harness
                    .store
                    .append_entry(tx, conversation, draft, by_task)
                    .await
                    .map_err(TaskRuntimeError::Invalid)?;
                tx.stage_submission_change(item.id, SubmissionChange::Placed { entry: record.id });
                users.push(item.id);
            }
        }
    }

    inbox::remove_selected(&mut inbox, &selected);
    stage_inbox_in(harness, tx, conversation, &inbox)?;
    Ok(BoundaryResult { users, reset })
}

/// The entry draft of one queued write (`EntryDraft` has no serde derive).
pub(crate) fn entry_draft_from_object(entry: &JsonObject) -> Result<EntryDraft, TaskRuntimeError> {
    let invalid = TaskRuntimeError::Invalid;
    let kind = entry
        .get("kind")
        .and_then(Value::as_str)
        .ok_or_else(|| invalid("an inbox write has no entry kind".to_owned()))?
        .to_owned();
    let model = match entry.get("model") {
        Some(Value::Array(messages)) => Some(messages.clone()),
        Some(_) => {
            return Err(invalid(
                "an inbox write's model must be an array".to_owned(),
            ))
        }
        None => None,
    };
    let data = entry.get("data").cloned();
    let head = match entry.get("head") {
        Some(Value::String(self_entry)) if self_entry == "self" => Some(HeadTarget::SelfEntry),
        Some(Value::Number(number)) => number
            .as_i64()
            .map(|raw| HeadTarget::Entry(EntryId::from_raw(raw))),
        Some(_) => {
            return Err(invalid(
                "an inbox write's head must be \"self\" or an entry id".to_owned(),
            ))
        }
        None => None,
    };
    let edits = match entry.get("edits") {
        Some(value) => Some(
            <Vec<ContextEdit> as serde::Deserialize>::deserialize(value)
                .map_err(|error| invalid(format!("an inbox write's edits are invalid: {error}")))?,
        ),
        None => None,
    };
    Ok(EntryDraft {
        kind,
        model,
        data,
        head,
        edits,
    })
}

/// The draft an input is placed as: `entry`'s kind and data, or `pi.user`,
/// carrying the user message (upstream `appendInput`).
pub(crate) fn input_draft(content: Value, entry: Option<InputEntry>, timestamp: i64) -> EntryDraft {
    let blocks: Vec<ContentBlock> =
        match <Vec<ContentBlock> as serde::Deserialize>::deserialize(&content) {
            Ok(blocks) => blocks,
            // A host that submitted a bare string is one text block.
            Err(_) => vec![ContentBlock::Text(TextContent {
                text: content.as_str().unwrap_or_default().to_owned(),
                text_signature: None,
            })],
        };
    let message = Message::User(UserMessage {
        role: UserRole::User,
        content: blocks,
        tools_added: None,
        tools_removed: None,
        sections: None,
        timestamp: timestamp as u64,
    });
    // A Message is a plain serde struct, so this cannot fail; the fallback
    // keeps the draft infallible without an `expect` in production code.
    let model = Some(vec![
        serde_json::to_value(message).unwrap_or(serde_json::Value::Null)
    ]);
    match entry {
        None => EntryDraft {
            kind: "pi.user".to_owned(),
            model,
            ..EntryDraft::default()
        },
        Some(entry) => EntryDraft {
            kind: entry.kind,
            data: entry.data,
            model,
            ..EntryDraft::default()
        },
    }
}

/// Start the next run with `inputs` (upstream `startRun`).
pub(crate) async fn start_run_in(
    harness: &Arc<GenerationHarness>,
    catalogue: &TaskCatalogue,
    tx: &mut Transaction,
    conversation: ConversationId,
    inputs: &[SubmissionId],
) -> Result<(), TaskRuntimeError> {
    let next = harness
        .store
        .create_task(
            catalogue,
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
    let mut live = load_live_in(harness, tx, conversation)?;
    assign_run(&mut live, next, inputs);
    stage_live_in(harness, tx, conversation, &live)
}

/// Point `pi.live` at a new generation task (upstream `startRun`'s tail).
pub(crate) fn assign_run(live: &mut LiveState, task_id: TaskId, inputs: &[SubmissionId]) {
    live.run = Some(RunState {
        task_id,
        inputs: inputs.to_vec(),
    });
}

/// Start a conversation-owned generation without a [`GenerationHarness`].
///
/// `Harness::submit` runs admission inside a session commit and has no
/// catalogue or store handle, so the task is created through the session's own
/// `stage_create_task` and `pi.live.run` is staged with the same document
/// pattern the session uses. Returns the new task id.
pub(crate) async fn start_run_in_state(
    state: &SessionState<'_>,
    tx: &mut Transaction,
    conversation: ConversationId,
    inputs: &[SubmissionId],
) -> Result<TaskId, StorageError> {
    let context = tx.context().clone();
    // The committed read precedes the task staging, which writes.
    let (live_value, live_committed) =
        read_conversation_document_state(state, tx, &context, &LIVE_DEFINITION, conversation)
            .await?;
    let snapshot = crate::session::facade::TaskSnapshot {
        kind: GENERATION_TASK_NAME.to_owned(),
        version: GENERATION_VERSION,
        checkpoint: initial_checkpoint(),
    };
    let options = crate::session::transaction::TaskOptions {
        conversation_id: Some(conversation),
        ownership: crate::session::transaction::TaskOwnership::Conversation,
        background: false,
        abandon_on_restart: false,
        submission_ids: inputs.to_vec(),
        trace: None,
    };
    let task =
        crate::session::facade::stage_create_task(tx, state, snapshot, json!({}), options).await?;
    let mut live = live_from_object(&live_value);
    assign_run(&mut live, task, inputs);
    stage_conversation_document_state(
        tx,
        conversation,
        &LIVE_DEFINITION,
        live_to_object(&live),
        live_committed,
    );
    Ok(task)
}

/// Read one conversation document's current value, materialized at its
/// definition's version.
///
/// A draft this transaction already staged wins (read-your-writes); the
/// committed record is returned only for staging an update.
pub(crate) async fn read_conversation_document_state(
    state: &SessionState<'_>,
    tx: &Transaction,
    context: &DurableContext,
    definition: &AnyDocDefinition,
    conversation: ConversationId,
) -> Result<(JsonObject, Option<StoredDocument>), StorageError> {
    let address = conversation_document_address(&definition.common.kind, conversation);
    let id = address_id(&address);
    if let Some(staged) = tx.latest_document(&id) {
        if !staged.retire {
            return Ok((staged.value.clone(), None));
        }
    }
    let storage = state.storage.storage();
    let record = state
        .storage
        .read(
            context,
            storage.find_document(address, DocumentPoint::Current),
        )
        .await?;
    let stored = match record {
        Some(record) => {
            state
                .storage
                .read(context, storage.document(record.id, DocumentPoint::Current))
                .await?
        }
        None => None,
    };
    let value = match &stored {
        Some(stored) => {
            definition.materialize_value(&stored.record, stored.version, stored.value.clone())?
        }
        None => definition.initial_value(),
    };
    Ok((value, stored))
}

/// Stage one conversation document, preserving its loaded incarnation when it
/// already exists.
pub(crate) fn stage_conversation_document_state(
    tx: &mut Transaction,
    conversation: ConversationId,
    definition: &AnyDocDefinition,
    value: JsonObject,
    committed: Option<StoredDocument>,
) {
    let address = conversation_document_address(&definition.common.kind, conversation);
    let id = address_id(&address);
    let retiring = tx.latest_document(&id).is_some_and(|staged| staged.retire);
    if !retiring {
        if let Some(staged) = tx.latest_document_mut(&id) {
            staged.value = value;
            return;
        }
    }
    let loaded = if retiring {
        None
    } else {
        committed.map(|stored| LoadedDocument {
            address_id: id.clone(),
            record: stored.record,
            stored_version: stored.version,
            value_version: definition.common.version,
            deltas_since_base: stored.deltas_since_base,
            value: stored.value,
        })
    };
    let created = loaded.is_none();
    tx.stage_document(StagedDocument {
        address,
        address_id: id,
        definition: Some(DocDefinition {
            kind: definition.common.kind.clone(),
            version: definition.common.version,
            semantics: definition.common.semantics,
        }),
        family: None,
        value,
        created,
        loaded,
        retire: false,
    });
}

/// The address of one conversation document.
pub(crate) fn conversation_document_address(
    kind: &str,
    conversation: ConversationId,
) -> DocumentAddress {
    DocumentAddress {
        kind: kind.to_owned(),
        scope: DocumentScope::Conversation {
            conversation_id: conversation,
        },
        key: None,
    }
}

// ─── shared helpers ─────────────────────────────────────────────────────────

/// Fault the task with `message`: the scheduler catches the panic and settles
/// the task `faulted`, exactly like an upstream throw from a phase.
pub(crate) fn fault(message: String) {
    panic!("{message}");
}

/// Append a provider result and add its usage (upstream `appendAssistant`).
pub(crate) async fn append_assistant_in(
    harness: &Arc<GenerationHarness>,
    tx: &mut Transaction,
    conversation: ConversationId,
    message: &AssistantMessage,
    by_task: TaskId,
) -> Result<EntryRecord, TaskRuntimeError> {
    record_usage_in(harness, tx, conversation, message)?;
    harness
        .store
        .append_entry(tx, conversation, assistant_draft(message), by_task)
        .await
        .map_err(TaskRuntimeError::Invalid)
}

pub(crate) fn assistant_draft(message: &AssistantMessage) -> EntryDraft {
    EntryDraft {
        kind: "pi.assistant".to_owned(),
        // Infallible for a plain serde struct; `unwrap_or` keeps the helper
        // total without an `expect` in production code.
        model: Some(vec![
            serde_json::to_value(message).unwrap_or(serde_json::Value::Null)
        ]),
        ..EntryDraft::default()
    }
}

/// Connect a throttled partial to its record (kept for the classification
/// commit's documented ordering).
///
/// Add one response's usage to `pi.usage` (upstream `recordUsage`).
pub(crate) fn record_usage_in(
    harness: &Arc<GenerationHarness>,
    tx: &mut Transaction,
    conversation: ConversationId,
    message: &AssistantMessage,
) -> Result<(), TaskRuntimeError> {
    let mut usage: UsageState = from_object(
        harness
            .store
            .document_in(tx, conversation, DocumentKind::Usage)
            .map_err(TaskRuntimeError::Invalid)?,
    );
    usage_add(
        &mut usage,
        UsageScope::Models,
        &format!("{}/{}", message.provider, message.model),
        &message.usage,
    );
    harness
        .store
        .stage_document(tx, conversation, DocumentKind::Usage, to_object(&usage))
        .map_err(TaskRuntimeError::Invalid)?;
    Ok(())
}

/// Append a committed partial left by an interrupted, aborted, faulted or
/// orphaned attempt as an aborted assistant entry, then clear it in `live`
/// (upstream `convertPartial` plus the caller's delete).
pub(crate) async fn convert_partial_in(
    harness: &Arc<GenerationHarness>,
    tx: &mut Transaction,
    conversation: ConversationId,
    by_task: TaskId,
    live: &mut LiveState,
    unreadable: &Mutex<Option<String>>,
) -> Result<(), TaskRuntimeError> {
    let partial = live
        .generation
        .as_mut()
        .and_then(|generation| generation.message.take());
    if let Some(partial) = partial {
        let mut message: AssistantMessage = match serde_json::from_value(partial) {
            Ok(message) => message,
            Err(error) => {
                let message = format!(
                    "the live generation partial is not a valid assistant message: {error}"
                );
                *unreadable
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(message.clone());
                return Err(TaskRuntimeError::Invalid(message));
            }
        };
        message.stop_reason = StopReason::Aborted;
        record_usage_in(harness, tx, conversation, &message)?;
        harness
            .store
            .append_entry(tx, conversation, assistant_draft(&message), by_task)
            .await
            .map_err(TaskRuntimeError::Invalid)?;
    }
    live.generation = None;
    Ok(())
}

pub(crate) fn load_live_in(
    harness: &Arc<GenerationHarness>,
    tx: &Transaction,
    conversation: ConversationId,
) -> Result<LiveState, TaskRuntimeError> {
    Ok(live_from_object(
        &harness
            .store
            .document_in(tx, conversation, DocumentKind::Live)
            .map_err(TaskRuntimeError::Invalid)?,
    ))
}

pub(crate) fn stage_live_in(
    harness: &Arc<GenerationHarness>,
    tx: &mut Transaction,
    conversation: ConversationId,
    live: &LiveState,
) -> Result<(), TaskRuntimeError> {
    harness
        .store
        .stage_document(tx, conversation, DocumentKind::Live, live_to_object(live))
        .map_err(TaskRuntimeError::Invalid)?;
    Ok(())
}

pub(crate) fn load_inbox_in(
    harness: &Arc<GenerationHarness>,
    tx: &Transaction,
    conversation: ConversationId,
) -> Result<InboxState, TaskRuntimeError> {
    Ok(from_object(
        harness
            .store
            .document_in(tx, conversation, DocumentKind::Inbox)
            .map_err(TaskRuntimeError::Invalid)?,
    ))
}

pub(crate) fn stage_inbox_in(
    harness: &Arc<GenerationHarness>,
    tx: &mut Transaction,
    conversation: ConversationId,
    inbox: &InboxState,
) -> Result<(), TaskRuntimeError> {
    harness
        .store
        .stage_document(tx, conversation, DocumentKind::Inbox, to_object(inbox))
        .map_err(TaskRuntimeError::Invalid)?;
    Ok(())
}

/// Decode a document object, falling back to the type's default.
pub(crate) fn from_object<T: DeserializeOwned + Default>(object: JsonObject) -> T {
    serde_json::from_value(Value::Object(object)).unwrap_or_default()
}

/// Encode a document value as an object.
pub(crate) fn to_object<T: Serialize>(value: &T) -> JsonObject {
    match serde_json::to_value(value) {
        Ok(Value::Object(object)) => object,
        _ => Map::new(),
    }
}

/// The declaration a registry tool registers for the model.
pub(crate) fn tool_declaration(tool: &ToolRegistration) -> Tool {
    Tool {
        name: tool.name.clone(),
        description: tool.description.clone(),
        parameters: tool.parameters.clone(),
        constrained_sampling: None,
    }
}

/// `CompactionResult.entryId`, when the result carried one.
pub(crate) fn compacted_entry_id(result: &Value) -> Option<EntryId> {
    result
        .get("entryId")
        .and_then(Value::as_i64)
        .map(EntryId::from_raw)
}

/// Error text for a generation whose blocking compaction ended without
/// completing (upstream `compactionFailure`).
pub(crate) fn compaction_failure(outcome: &TaskOutcome) -> String {
    match outcome {
        TaskOutcome::Failed { error, .. } | TaskOutcome::Faulted { error } => {
            format!("Compaction failed: {}", error.message)
        }
        TaskOutcome::Orphaned { reason } => format!("Compaction failed: {reason}"),
        TaskOutcome::Aborted { .. } => "Compaction was aborted".to_owned(),
        TaskOutcome::Completed { .. } => "Compaction completed".to_owned(),
    }
}
