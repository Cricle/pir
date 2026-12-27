use super::*;

pub(crate) fn print_compaction_hook_impl(
    PrintCompactionInputs {
        config,
        model,
        registry,
        api_key,
        thinking_level,
        hooks,
        session,
        projected,
        plugins,
        runtime,
        session_events,
        provider_retry,
        thinking_budgets,
        agent_retry,
    }: PrintCompactionInputs,
    aborted: Option<pir_ai_types::AbortSignal>,
) -> CompactionFn {
    // The summarizer completes against the same (routed) model the threshold
    // was checked against (agent_session `complete_fn_for`), with the same
    // per-request transport hooks (upstream compaction summaries go through
    // the session streamFn, so the extension transport hooks fire for them
    // too — sdk.ts:420-434).
    let complete_model = model.clone();
    // P2-S8-4 print residual: the threshold summarizer is a session-scoped
    // request even though print has no AgentSession. A standalone scope keeps
    // a child/sibling's shared dynamic provider from capturing this request
    // while leaving print's own (owner-less) registrations and static
    // providers resolvable.
    let complete_session = registry.standalone_provider_session();
    let complete: Arc<compaction::CompleteFn> = Arc::new(Box::new(move |context| {
        let registry = Arc::clone(&registry);
        let key = complete_session.key().clone();
        let model = complete_model.clone();
        let mut options = pir_ai_types::StreamOptions {
            api_key: api_key.clone(),
            reasoning: Some(thinking_level),
            thinking_budgets,
            hooks: hooks.clone(),
            ..Default::default()
        };
        // Summarizer requests carry the same `settings.retry.provider.*`
        // budget (upstream sdk.ts:420-434 routes every session request,
        // compaction included, through the same request options).
        print_apply_provider_retry(&mut options, provider_retry);
        Box::pin(async move {
            let stream = registry.stream_resolving_auth_for(Some(&key), model, context, options);
            // Completion consumer: drain while waiting (bounded queue; see
            // `drain_and_result`).
            match stream.drain_and_result().await {
                Some(message) => Ok((*message).clone()),
                None => Err("summarization stream did not terminate".to_owned()),
            }
        })
    }));
    // Flipped after a successful compaction (see the doc above): later turns
    // of the SAME print run rebuild the cut basis from the live session
    // instead of re-slicing the pre-compaction snapshot.
    let snapshot_stale = Arc::new(std::sync::atomic::AtomicBool::new(false));
    Box::new(move |context: Arc<pir_ai_types::Context>| {
        let config = config.clone();
        let model = model.clone();
        let complete = Arc::clone(&complete);
        let session = Arc::clone(&session);
        let projected = projected.clone();
        let snapshot_stale = Arc::clone(&snapshot_stale);
        let plugins = plugins.clone();
        let runtime = runtime.clone();
        let session_events = session_events.clone();
        let aborted = aborted.clone();
        Box::pin(async move {
            // LEAN PAGED CONTEXT (the linear paged prompt builder above):
            // `projected` is None while the manager still holds only its tail
            // window, and the live `context` is the complete transcript. The
            // threshold is decided on that context directly; only a firing
            // threshold pays `widen_to_full` (the per-entry cut basis and the
            // compaction append need the resident entries). A sub-threshold
            // turn — the compaction-disabled / huge-window case — returns the
            // SAME Arc without touching the file again.
            if projected.is_none() {
                // Compaction disabled: every turn is a no-op; do not even
                // scan the context's token estimate.
                if !config.enabled {
                    return context;
                }
                let mut guard = session.lock().await;
                if let Some(manager) = guard.as_mut() {
                    if manager.is_paged() {
                        if !compaction::should_compact(context.as_ref(), &model, &config) {
                            return context;
                        }
                        if let Err(error) = manager.widen_to_full() {
                            eprintln!("[session] paged widening failed: {error}");
                            return context;
                        }
                    }
                }
            }
            // PAGED fast path (a session opened tail-first, see
            // `SessionManager::open_paged`): the skipped prefix is summarized
            // straight from the file, chunk by chunk, so a 100 MB transcript
            // never becomes resident. Falls through to the resident pipeline
            // when the session is not paged, when the prefix needs the full
            // projection (`context_edit`), or when a widening already happened.
            enum PagedOutcome {
                Compacted(Box<compaction::CompactionResult>),
                Skip,
                Failed(String),
                Resident,
            }
            // Whether the paged run's `compaction_start` frame was emitted
            // (only then may a matching `compaction_end` follow).
            let mut paged_started = false;
            // The shared session is NOT held across the provider calls: the
            // bounded resident view is captured under the lock (the same
            // discipline agent_session/compact.rs uses for the resident
            // pipeline), the guard is dropped, and the summarizer streams
            // while every other `SharedSession` user (background-result
            // persistence, per-message persistence, header reads) stays live.
            // The capture-time identity/leaf is the commit-time staleness
            // check: if the session was replaced or the leaf left the captured
            // branch, the compaction entry is not appended over a moved target.
            #[allow(clippy::large_enum_variant)]
            enum PagedPreparation {
                Inputs(compaction::paged::PagedCompactionInputs),
                Failed(String),
                Skip,
                Resident,
            }
            let (paged_preparation, paged_stamp) = {
                let guard = session.lock().await;
                match guard.as_ref() {
                    // A `session_before_compact` handler must observe (and be
                    // able to cancel/replace) every threshold run. The paged
                    // fast path summarizes straight from the file without
                    // materializing the borrowed preparation the event
                    // carries, so with a handler registered the run takes the
                    // widening fallback below — the same compaction, one
                    // event-complete path. Handler-less paged runs keep the
                    // streaming fast path.
                    Some(paged_session)
                        if paged_session.is_paged()
                            && !plugins.as_ref().is_some_and(|plugins| {
                                plugins.has_handlers("session_before_compact")
                            }) =>
                    {
                        let stamp = PagedStamp {
                            session_id: paged_session.id().to_owned(),
                            session_file: paged_session
                                .session_file()
                                .map(std::path::Path::to_path_buf),
                            leaf_id: paged_session.leaf_id().map(str::to_owned),
                        };
                        // The trigger is decided BEFORE the run so the
                        // lifecycle frames bracket real work: the pre-check is
                        // the same estimator+gate `compact_paged_inputs`
                        // applies over the SAME captured projection, so a
                        // threshold-not-met turn stays SILENT.
                        // The threshold must see the FULL request the loop is
                        // about to send: the live context carries this
                        // request's system prompt and tool declarations.
                        match compaction::paged::PagedCompactionInputs::capture(
                            paged_session,
                            compaction::paged::PagedRequestPrompt {
                                system_prompt: context.system_prompt.as_deref(),
                                tools: context.tools.as_deref(),
                            },
                        ) {
                            Ok(inputs) if inputs.threshold_met(&model, &config) => {
                                (PagedPreparation::Inputs(inputs), Some(stamp))
                            }
                            Ok(_) => (PagedPreparation::Skip, Some(stamp)),
                            Err(compaction::PagedCompactionError::Unsupported(reason)) => {
                                (PagedPreparation::Failed(reason), Some(stamp))
                            }
                            Err(compaction::PagedCompactionError::ThresholdNotMet) => {
                                (PagedPreparation::Skip, Some(stamp))
                            }
                            Err(compaction::PagedCompactionError::Failed(error)) => {
                                (PagedPreparation::Failed(error), Some(stamp))
                            }
                        }
                    }
                    _ => (PagedPreparation::Resident, None),
                }
            };
            let paged_outcome = match paged_preparation {
                PagedPreparation::Inputs(inputs) => {
                    emit_compaction_event(&session_events, compaction_start_frame());
                    paged_started = true;
                    match with_threshold_compaction_retry_events(
                        &session_events,
                        agent_retry,
                        aborted.clone(),
                        compaction::paged::compact_paged_inputs(
                            inputs,
                            &model,
                            &config,
                            Arc::clone(&complete),
                            None,
                        ),
                    )
                    .await
                    {
                        Ok(paged) => PagedOutcome::Compacted(Box::new(paged.result)),
                        Err(compaction::PagedCompactionError::ThresholdNotMet) => {
                            // Unreachable after a met pre-check (same captured
                            // projection); carried so the Skip arm can close
                            // the pair defensively and a start never dangles.
                            PagedOutcome::Skip
                        }
                        Err(compaction::PagedCompactionError::Unsupported(reason)) => {
                            // The prefix holds a `context_edit`: this attempt
                            // cannot summarize anything. Close its pair
                            // truthfully, then fall over to the widening
                            // fallback below, which runs its own gate + pair.
                            emit_compaction_event(&session_events, compaction_end_failure(reason));
                            PagedOutcome::Resident
                        }
                        Err(compaction::PagedCompactionError::Failed(error)) => {
                            PagedOutcome::Failed(error)
                        }
                    }
                }
                PagedPreparation::Skip => PagedOutcome::Skip,
                PagedPreparation::Failed(error) => PagedOutcome::Failed(error),
                PagedPreparation::Resident => PagedOutcome::Resident,
            };
            match paged_outcome {
                PagedOutcome::Compacted(compacted) => {
                    // Re-lock ONLY for the append. The summarizer ran with the
                    // lock released, so the session may have advanced (new
                    // persisted messages keep the captured leaf an ancestor of
                    // the new leaf: still valid) or changed identity/branch
                    // (stale: append nothing and report the failure).
                    let mut failure: Option<String> = None;
                    let mut appended_entry_id: Option<String> = None;
                    {
                        let mut guard = session.lock().await;
                        match guard.as_mut() {
                            Some(current) => {
                                if let Some(stamp) = paged_stamp.as_ref() {
                                    if !paged_compaction_target_valid(current, stamp) {
                                        failure = Some(
                                            "session changed during paged compaction; the compaction entry was not persisted"
                                                .to_owned(),
                                        );
                                    }
                                }
                                if failure.is_none() {
                                    match current.append_compaction_with_usage(
                                        compacted.summary.clone(),
                                        compacted.first_kept_entry_id.as_deref(),
                                        compacted.tokens_before,
                                        Some(print_compaction_details(&compacted)),
                                        Some(compacted.usage),
                                        false,
                                    ) {
                                        Ok(entry_id) => appended_entry_id = Some(entry_id),
                                        Err(error) => {
                                            // Storage did not take the
                                            // compaction: the context must stay
                                            // the pre-compaction one, the
                                            // snapshot fresh, and the next turn
                                            // retries (agent_session/compact.rs's
                                            // threshold persistence-failure
                                            // contract).
                                            eprintln!(
                                                "[session] paged compaction persistence failed: {error}"
                                            );
                                            failure = Some(error.to_string());
                                        }
                                    }
                                }
                            }
                            None => {
                                failure = Some(
                                    "session storage was detached during paged compaction; the compaction entry was not persisted"
                                        .to_owned(),
                                );
                            }
                        }
                    }
                    if let Some(error) = failure {
                        report_threshold_compaction_failure(
                            &plugins,
                            &runtime,
                            &session_events,
                            &error,
                            paged_started,
                        )
                        .await;
                        return context;
                    }
                    // The rebuilt context is shorter than the prompt-start
                    // snapshot and the session leaf path now carries this
                    // compaction boundary: later turns of the run rebuild the
                    // metadata from the live session (see `snapshot_stale`).
                    snapshot_stale.store(true, std::sync::atomic::Ordering::SeqCst);
                    // A real compaction returns a NEW shared context (the
                    // loop's `Arc::ptr_eq` check fires `Compaction`). The
                    // lifecycle frames close AFTER the entry is persisted and
                    // the rebuilt context exists (`estimatedTokensAfter`):
                    // `session_compact` first, then `compaction_end`, the
                    // AgentSession success order.
                    let rebuilt = Arc::new(compaction::rebuilt_context(&context, &compacted));
                    let estimated_tokens_after =
                        compaction::estimate_context_tokens(&rebuilt.messages).tokens;
                    crate::agent_session::emit_session_compact_success(
                        plugins.as_deref(),
                        "threshold",
                        print_compaction_result_wire(&compacted, estimated_tokens_after),
                        print_compaction_entry_wire(&session, appended_entry_id.as_deref()).await,
                        false,
                    )
                    .await;
                    emit_compaction_event(
                        &session_events,
                        compaction_end_success(&compacted, &rebuilt.messages),
                    );
                    return rebuilt;
                }
                PagedOutcome::Skip => {
                    // Nothing ran: the trigger never fired, so the no-op stays
                    // silent (upstream emits no lifecycle events for a
                    // threshold that is not met). The impossible
                    // `ThresholdNotMet` after a met pre-check is closed
                    // defensively, so an emitted start can never dangle.
                    if paged_started {
                        // A start was emitted: close BOTH halves (the
                        // `compaction_end` failure frame and the extension
                        // `session_compact_failed`), never a dangling pair.
                        report_threshold_compaction_failure(
                            &plugins,
                            &runtime,
                            &session_events,
                            "the paged threshold no longer holds",
                            true,
                        )
                        .await;
                    }
                    if let Some(full) = widen_paged_context(&session, &context).await {
                        return full;
                    }
                    return context;
                }
                PagedOutcome::Failed(error) => {
                    // `compaction_end` first, then the extension failure event
                    // (agent_session's catch order); only a run that started (a
                    // met pre-check) has a session-event frame to close. A
                    // pre-check projection failure reports through the
                    // extension event alone.
                    report_threshold_compaction_failure(
                        &plugins,
                        &runtime,
                        &session_events,
                        &error,
                        paged_started,
                    )
                    .await;
                    // Never send the resident tail window as if it were the
                    // whole history after a failed paged compaction.
                    if let Some(full) = widen_paged_context(&session, &context).await {
                        return full;
                    }
                    return context;
                }
                PagedOutcome::Resident => {
                    // A PAGED session reaching the resident pipeline (a prefix
                    // `context_edit`): the live context is a tail window, so
                    // widening first and running the pipeline over the FULL
                    // projection is the only correct fallback — this costs the
                    // resident transcript, which is exactly why the paged path
                    // exists.
                    let widened = {
                        let mut guard = session.lock().await;
                        match guard.as_mut() {
                            Some(paged_session) if paged_session.is_paged() => {
                                if let Err(error) = paged_session.widen_to_full() {
                                    eprintln!("[session] paged widening failed: {error}");
                                    None
                                } else {
                                    paged_session.build_session_projection().ok()
                                }
                            }
                            _ => None,
                        }
                    };
                    if let Some(projection) = widened {
                        let branch = {
                            let guard = session.lock().await;
                            guard
                                .as_ref()
                                .map(|session| session.branch_path_meta(None))
                                .unwrap_or_default()
                        };
                        // The widened fallback's OWN trigger gate (the resident
                        // pipeline's estimator+gate pair over the full
                        // projection): a run that does not trigger stays
                        // SILENT, exactly like the resident path below.
                        let metas =
                            compaction::ProjectionEntryMeta::from_projection(&projection.entries);
                        let refs = compaction::projection_cut_refs(&metas, &projection.messages);
                        if !print_compaction_threshold_met(
                            &refs,
                            &branch,
                            &projection.messages,
                            context.system_prompt.as_deref(),
                            context.tools.as_deref(),
                            &model,
                            &config,
                        ) {
                            return context;
                        }
                        // Nothing to compact (the keep-recent window covers the
                        // whole widened transcript) is a no-op, not a run: the
                        // same silent return the resident path takes (upstream's
                        // threshold flow checks the preparation before it emits
                        // `compaction_start`).
                        let prepared =
                            match compaction::prepare_compaction_refs(&refs, &branch, &config) {
                                Some(prepared) => prepared,
                                None => return context,
                            };
                        emit_compaction_event(&session_events, compaction_start_frame());
                        let mut from_extension = false;
                        let aborted_now =
                            aborted.as_ref().is_some_and(|signal| signal.is_aborted());
                        let compacted = match dispatch_print_before_compact(
                            &plugins,
                            &prepared,
                            &session,
                            aborted_now,
                        )
                        .await
                        {
                            crate::agent_session::BeforeCompactDecision::Cancel => {
                                report_threshold_compaction_cancel(
                                    &plugins,
                                    &runtime,
                                    &session_events,
                                )
                                .await;
                                return context;
                            }
                            crate::agent_session::BeforeCompactDecision::Replace(result) => {
                                from_extension = true;
                                *result
                            }
                            crate::agent_session::BeforeCompactDecision::Proceed => {
                                match with_threshold_compaction_retry_events(
                                    &session_events,
                                    agent_retry,
                                    aborted.clone(),
                                    compaction::compact_with_preparation_refs(
                                        prepared,
                                        &model,
                                        Arc::clone(&complete),
                                        None,
                                    ),
                                )
                                .await
                                {
                                    Ok(compacted) => compacted,
                                    Err(error) => {
                                        // `compaction_end` first, then the
                                        // extension `session_compact_failed`
                                        // (agent_session's catch order); the
                                        // run continues un-compacted with the
                                        // original context.
                                        report_threshold_compaction_failure(
                                            &plugins,
                                            &runtime,
                                            &session_events,
                                            &error,
                                            true,
                                        )
                                        .await;
                                        return context;
                                    }
                                }
                            }
                        };
                        return match apply_print_compaction_result(
                            compacted,
                            from_extension,
                            &context,
                            &session,
                            &plugins,
                            &session_events,
                        )
                        .await
                        {
                            Ok(rebuilt) => {
                                // The widened session was compacted in place:
                                // a prompt-start snapshot (taken over the
                                // paged window) no longer describes the
                                // rebuilt context.
                                snapshot_stale.store(true, std::sync::atomic::Ordering::SeqCst);
                                rebuilt
                            }
                            Err(error) => {
                                eprintln!(
                                    "[session] widening compaction persistence failed: {error}"
                                );
                                report_threshold_compaction_failure(
                                    &plugins,
                                    &runtime,
                                    &session_events,
                                    &error,
                                    true,
                                )
                                .await;
                                context
                            }
                        };
                    }
                }
            }
            // The trigger and the whole pipeline run over a BORROWED basis:
            // per-entry metadata zipped with the live context's own message
            // slices. Nothing is copied out of the context (the former shape
            // deep-cloned the snapshot, the branch and every newer message on
            // every threshold-triggering request), and a sub-threshold request
            // returns the SAME `Arc` (the loop detects the no-op compaction by
            // pointer identity).
            //
            // A compaction rebuilt this run's context ([summary, retained
            // tail]) and moved the session leaf onto the new compaction
            // entry, so the prompt-start snapshot no longer describes the
            // entries the live context's messages came from. Rebuild the
            // metadata from the LIVE session (metadata only — no second
            // materialization of the conversation, the same basis
            // `agent_session/compact.rs` uses once its snapshot is stale);
            // only a fresh snapshot (or a session-less run) uses the
            // captured one.
            let snapshot_fresh =
                projected.is_some() && !snapshot_stale.load(std::sync::atomic::Ordering::SeqCst);
            let mut owned_metas: Vec<compaction::ProjectionEntryMeta> = Vec::new();
            let mut owned_branch: Vec<compaction::PathEntryMeta> = Vec::new();
            if !snapshot_fresh {
                let guard = session.lock().await;
                if let Some(current) = guard.as_ref() {
                    owned_metas = current.projection_entry_meta();
                    owned_branch = current.branch_path_meta(None);
                }
            }
            let (metas, branch) = match (&projected, snapshot_fresh) {
                (Some((metas, branch)), true) => (metas.as_slice(), branch.as_slice()),
                _ => (owned_metas.as_slice(), owned_branch.as_slice()),
            };
            let refs: Vec<compaction::CutEntryRef<'_>> = if metas.is_empty() {
                context
                    .messages
                    .iter()
                    .map(compaction::CutEntryRef::from_message)
                    .collect()
            } else {
                compaction::projection_cut_refs(metas, &context.messages)
            };
            // Upstream reads the last assistant usage from the live context:
            // an O(1) check when the caller is already over the window
            // (`should_compact` on the raw context). The gate is the shared
            // estimator+gate pair (`print_compaction_threshold_met`), so
            // threshold-unmet turns (and everything that follows) stay silent.
            if !print_compaction_threshold_met(
                &refs,
                branch,
                &context.messages,
                context.system_prompt.as_deref(),
                context.tools.as_deref(),
                &model,
                &config,
            ) {
                return context;
            }
            let prepared = match compaction::prepare_compaction_refs(&refs, branch, &config) {
                Some(prepared) => prepared,
                None => return context,
            };
            // The trigger is known to fire and the cut plan exists: the
            // lifecycle pair brackets the summarizer run (upstream
            // `_runAutoCompaction("threshold")` emits `compaction_start` once
            // the preparation succeeded and one `compaction_end` on every
            // exit).
            emit_compaction_event(&session_events, compaction_start_frame());
            let mut from_extension = false;
            let aborted_now = aborted.as_ref().is_some_and(|signal| signal.is_aborted());
            let compacted =
                match dispatch_print_before_compact(&plugins, &prepared, &session, aborted_now)
                    .await
                {
                    crate::agent_session::BeforeCompactDecision::Cancel => {
                        report_threshold_compaction_cancel(&plugins, &runtime, &session_events)
                            .await;
                        return context;
                    }
                    crate::agent_session::BeforeCompactDecision::Replace(result) => {
                        from_extension = true;
                        *result
                    }
                    crate::agent_session::BeforeCompactDecision::Proceed => {
                        match with_threshold_compaction_retry_events(
                            &session_events,
                            agent_retry,
                            aborted.clone(),
                            compaction::compact_with_preparation_refs(
                                prepared, &model, complete, None,
                            ),
                        )
                        .await
                        {
                            Ok(compacted) => compacted,
                            Err(error) => {
                                // `compaction_end` first, then the extension
                                // `session_compact_failed` (agent_session's catch
                                // order). The run continues un-compacted with the
                                // original context.
                                report_threshold_compaction_failure(
                                    &plugins,
                                    &runtime,
                                    &session_events,
                                    &error,
                                    true,
                                )
                                .await;
                                return context;
                            }
                        }
                    }
                };
            match apply_print_compaction_result(
                compacted,
                from_extension,
                &context,
                &session,
                &plugins,
                &session_events,
            )
            .await
            {
                Ok(rebuilt) => {
                    // The rebuilt context is shorter than the prompt-start
                    // snapshot and the session leaf path now carries this
                    // compaction boundary: the NEXT threshold check of this
                    // run rebuilds its metadata from the live session, never
                    // from the pre-compaction snapshot.
                    snapshot_stale.store(true, std::sync::atomic::Ordering::SeqCst);
                    rebuilt
                }
                Err(error) => {
                    report_threshold_compaction_failure(
                        &plugins,
                        &runtime,
                        &session_events,
                        &error,
                        true,
                    )
                    .await;
                    context
                }
            }
        })
    })
}
