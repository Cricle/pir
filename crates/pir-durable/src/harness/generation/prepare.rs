use super::*;

// ─── prepare ────────────────────────────────────────────────────────────────

pub(crate) async fn prepare(
    harness: &Arc<GenerationHarness>,
    task: &RunningTask,
    runtime: &TaskRuntime,
    context: DurableContext,
) {
    let GenerationCheckpoint::Prepare {
        attempt,
        compacted,
        overflow,
        threshold: blocked,
    } = checkpoint_of(task)
    else {
        return;
    };
    let conversation = runtime.conversation_id();
    let settings = (harness.settings)();

    let agent_state = match harness
        .store
        .document(conversation, DocumentKind::Agent)
        .await
    {
        Ok(state) => state,
        Err(error) => {
            return fault(format!(
                "prepare could not read the agent document: {error}"
            ))
        }
    };
    let agent = harness.agent.resolve(conversation, &agent_state);
    let Some(model_ref) = agent.model.clone() else {
        return fail_no_model(harness, runtime, None, context).await;
    };
    let Some(model) = harness
        .models
        .get_model(&model_ref.provider, &model_ref.model_id)
    else {
        return fail_no_model(harness, runtime, Some(model_ref), context).await;
    };

    // The blocking compaction this generation waited for decides whether the
    // request can proceed at all (spec §8.3).
    if let Some(child) = compacted {
        let outcomes = match runtime.outcomes(&[child]).await {
            Ok(outcomes) => outcomes,
            Err(error) => {
                return fault(format!(
                    "prepare could not read the compaction outcome: {error}"
                ))
            }
        };
        let outcome = outcomes.first();
        if let Some(text) = &overflow {
            let completed = matches!(
                outcome,
                Some(TaskOutcome::Completed { result }) if compacted_entry_id(result).is_some()
            );
            if !completed {
                return fail_model_error(harness, runtime, text.clone(), context).await;
            }
        }
        // A threshold compaction that found nothing to compact or was declined
        // leaves a request that may still fit. One that failed left a context
        // it judged too large.
        if blocked == Some(true) {
            if let Some(outcome) = outcome {
                if !matches!(outcome, TaskOutcome::Completed { .. }) {
                    let text = compaction_failure(outcome);
                    return fail_model_error(harness, runtime, text, context).await;
                }
            }
        }
    }

    let view = match harness.store.context(conversation, None).await {
        Ok(view) => view,
        Err(error) => return fault(format!("prepare could not read the context: {error}")),
    };
    let shown = replay_sections(&view.messages);
    let input = PromptInput {
        conversation_id: conversation,
        shown: shown.clone(),
    };
    let desired = render_sections(&agent.sections, &input, &shown);
    let declared: Vec<Tool> = agent.tools.iter().map(tool_declaration).collect();
    let now = runtime.now().unwrap_or(0);
    let entries = plan_system_entries(&view, &desired, &declared, now as u64);

    let threshold = if compacted.is_none() {
        let policy = compaction::compaction_policy(&settings, &model_ref);
        let extra: Vec<Message> = entries
            .iter()
            .flat_map(|entry| entry.model.clone().unwrap_or_default())
            .filter_map(|value| serde_json::from_value(value).ok())
            .collect();
        compaction::threshold_compaction(&view, &extra, model.context_window, &policy)
    } else {
        None
    };

    if threshold == Some(CompactionTrigger::Blocking) {
        let Some(compaction) = harness.compaction.clone() else {
            return fault("the compaction seam is not wired".to_owned());
        };
        let catalogue = runtime.registry();
        let task_id = runtime.task_id();
        let _ = runtime
            .commit(
                move |tx, _current| {
                    Box::pin(async move {
                        let child = compaction
                            .create(
                                &catalogue,
                                tx,
                                conversation,
                                CompactionReason::Threshold,
                                Some(task_id),
                            )
                            .await
                            .map_err(TaskRuntimeError::Invalid)?;
                        let checkpoint = GenerationCheckpoint::Prepare {
                            attempt,
                            compacted: Some(child),
                            overflow: None,
                            threshold: Some(true),
                        };
                        Ok(Some(NextTaskState::Waiting {
                            checkpoint: checkpoint_value(&checkpoint),
                            on: vec![child],
                            policy: JoinPolicy::AllSettled,
                        }))
                    })
                },
                context.clone(),
            )
            .await;
        return;
    }

    let background = threshold == Some(CompactionTrigger::Background);
    // Committed read, hoisted: the request's cutoff is the newest entry of the
    // conversation before this phase's own appends.
    let previously_latest = harness
        .store
        .latest_entry(conversation)
        .await
        .unwrap_or(None);
    let host = harness.clone();
    let catalogue = runtime.registry();
    let stream_options = settings.stream.clone();
    let thinking_level = agent.thinking_level;
    let _ = runtime
        .commit(
            move |tx, current| {
                Box::pin(async move {
                    let task_id = current.id;
                    let mut cutoff = previously_latest;
                    for entry in entries {
                        let record = host
                            .store
                            .append_entry(tx, conversation, entry, task_id)
                            .await
                            .map_err(TaskRuntimeError::Invalid)?;
                        cutoff = Some(record.id);
                    }
                    let Some(cutoff) = cutoff else {
                        return Err(TaskRuntimeError::Invalid(format!(
                            "Conversation {conversation} has no entries to send"
                        )));
                    };
                    // Checked in this commit, so a compaction admitted during
                    // preparation counts.
                    if background {
                        let live = load_live_in(&host, tx, conversation)?;
                        if live.compactions.is_none() {
                            if let Some(compaction) = &host.compaction {
                                compaction
                                    .create(
                                        &catalogue,
                                        tx,
                                        conversation,
                                        CompactionReason::Threshold,
                                        None,
                                    )
                                    .await
                                    .map_err(TaskRuntimeError::Invalid)?;
                            }
                        }
                    }
                    let checkpoint = GenerationCheckpoint::Request {
                        attempt,
                        compacted,
                        model: model_ref,
                        thinking_level,
                        stream_options,
                        cutoff,
                    };
                    Ok(Some(next_running(checkpoint)))
                })
            },
            context,
        )
        .await;
}
