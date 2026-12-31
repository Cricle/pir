use super::*;

/// Run one threshold compaction attempt with the summarizer-usage sink
/// installed, and persist the burned usage as a `usage` session entry when the
/// attempt fails (ACC3-002).
///
/// A FAILED attempt returns no `CompactionResult`, so the tokens the provider
/// already billed for its successful chunks used to vanish from
/// `session_stats` (measured: 3 chunks = 19,145 tokens unrecorded, −14%).
/// The compaction entry still carries the usage on success; this only fires
/// for a failed/aborted attempt, so nothing is counted twice.
async fn with_failed_compaction_usage<T, E, F>(
    session: &SharedSession,
    model: &pir_ai_types::Model,
    future: F,
    failed: impl Fn(&Result<T, E>) -> bool,
) -> Result<T, E>
where
    F: std::future::Future<Output = Result<T, E>>,
{
    let sink = compaction::summarization_usage_sink();
    let result = compaction::with_summarization_usage_sink(Arc::clone(&sink), future).await;
    if failed(&result) {
        let usage = compaction::summarization_usage_total(&sink);
        if usage.total_tokens > 0 {
            let mut guard = session.lock().await;
            if let Some(manager) = guard.as_mut() {
                let _ = manager.append_usage(
                    "compaction_failed",
                    &model.provider,
                    &model.id,
                    usage,
                    Some("tokens burned by a failed compaction attempt"),
                );
            }
        }
    }
    result
}

/// The input source one threshold attempt summarizes from.
enum ThresholdInput<'a> {
    /// Resident or widened: a borrowed cut plan over the live messages and
    /// their metadata. `session_before_compact` runs before the summarizer.
    Borrowed(compaction::BorrowedCompactionPreparation<'a>),
    /// Paged (windowed inputs): streaming inputs over the skipped on-disk
    /// prefix. The fast path never dispatches `session_before_compact` (a
    /// handler forces the widened path), and the captured leaf stamp gates
    /// the append.
    Paged {
        inputs: compaction::paged::PagedCompactionInputs,
        stamp: PagedStamp,
    },
}

/// Where one threshold attempt left the run.
enum ThresholdOutcome {
    /// The compaction entry was persisted and the context rebuilt.
    Rebuilt(Arc<pir_ai_types::Context>),
    /// Nothing changed (`session_before_compact` cancel, summarizer error or
    /// a persistence failure): the caller keeps its pre-compaction context.
    Unchanged,
    /// A paged attempt failed after its start frame: the caller widens the
    /// live paged context and keeps it un-compacted.
    Failed,
    /// The paged prefix cannot be summarized in place (`context_edit`): the
    /// caller reruns the pipeline over the widened projection.
    WidenAndRetry,
}

/// One threshold pipeline for every input source: `compaction_start`, the
/// pre-compaction dispatch (borrowed sources), the retried summarizer with the
/// failed-usage sink, and the persisted success surface. The three former
/// copies drifted (only the widened one printed a persistence failure); the
/// persistence failure handling below is the single one every source runs.
#[allow(clippy::too_many_arguments)]
async fn run_threshold_compaction(
    input: ThresholdInput<'_>,
    context: &Arc<pir_ai_types::Context>,
    session: &SharedSession,
    model: &pir_ai_types::Model,
    config: &CompactionConfig,
    complete: &Arc<compaction::CompleteFn>,
    aborted: &Option<pir_ai_types::AbortSignal>,
    agent_retry: Option<pir_ai_types::util::AgentRetryPolicy>,
    plugins: &Option<Arc<PluginHost>>,
    runtime: &Option<crate::extensions::ExtensionHandle>,
    session_events: &Option<PrintSessionEventSink>,
    snapshot_stale: &std::sync::atomic::AtomicBool,
) -> ThresholdOutcome {
    // The trigger is known to fire and the cut plan exists: the lifecycle
    // pair brackets the summarizer run (upstream `_runAutoCompaction(
    // "threshold")` emits `compaction_start` once the preparation succeeded
    // and one `compaction_end` on every exit).
    emit_compaction_event(session_events, compaction_start_frame());
    let mut from_extension = false;
    let (compacted, stamp) = match input {
        ThresholdInput::Borrowed(prepared) => {
            let aborted_now = aborted.as_ref().is_some_and(|signal| signal.is_aborted());
            match dispatch_print_before_compact(plugins, &prepared, session, aborted_now).await {
                crate::agent_session::BeforeCompactDecision::Cancel => {
                    report_threshold_compaction_cancel(plugins, runtime, session_events).await;
                    return ThresholdOutcome::Unchanged;
                }
                crate::agent_session::BeforeCompactDecision::Replace(result) => {
                    from_extension = true;
                    (*result, None)
                }
                crate::agent_session::BeforeCompactDecision::Proceed => {
                    match with_failed_compaction_usage(
                        session,
                        model,
                        with_threshold_compaction_retry_events(
                            session_events,
                            agent_retry,
                            aborted.clone(),
                            compaction::compact_with_preparation_refs(
                                prepared,
                                model,
                                Arc::clone(complete),
                                None,
                            ),
                        ),
                        |result| result.is_err(),
                    )
                    .await
                    {
                        Ok(compacted) => (compacted, None),
                        Err(error) => {
                            // `compaction_end` first, then the extension
                            // `session_compact_failed` (agent_session's catch
                            // order). The run continues un-compacted with the
                            // original context.
                            report_threshold_compaction_failure(
                                plugins,
                                runtime,
                                session_events,
                                &error,
                                true,
                            )
                            .await;
                            return ThresholdOutcome::Unchanged;
                        }
                    }
                }
            }
        }
        ThresholdInput::Paged { inputs, stamp } => {
            match with_failed_compaction_usage(
                session,
                model,
                with_threshold_compaction_retry_events(
                    session_events,
                    agent_retry,
                    aborted.clone(),
                    compaction::paged::compact_paged_inputs(
                        inputs,
                        model,
                        config,
                        Arc::clone(complete),
                        None,
                    ),
                ),
                |result| matches!(result, Err(compaction::PagedCompactionError::Failed(_))),
            )
            .await
            {
                Ok(paged) => (paged.result, Some(stamp)),
                Err(compaction::PagedCompactionError::ThresholdNotMet) => {
                    // Unreachable after a met pre-check (same captured
                    // projection); close the pair truthfully instead of
                    // leaving a dangling start.
                    report_threshold_compaction_failure(
                        plugins,
                        runtime,
                        session_events,
                        "the paged threshold no longer holds",
                        true,
                    )
                    .await;
                    return ThresholdOutcome::Failed;
                }
                Err(compaction::PagedCompactionError::Unsupported(reason)) => {
                    // The prefix holds a `context_edit`: this attempt cannot
                    // summarize anything. Close its pair truthfully, then let
                    // the caller run the widened fallback (its own gate and
                    // lifecycle pair).
                    emit_compaction_event(session_events, compaction_end_failure(reason));
                    return ThresholdOutcome::WidenAndRetry;
                }
                Err(compaction::PagedCompactionError::Failed(error)) => {
                    report_threshold_compaction_failure(
                        plugins,
                        runtime,
                        session_events,
                        &error,
                        true,
                    )
                    .await;
                    return ThresholdOutcome::Failed;
                }
            }
        }
    };
    match apply_print_compaction_result(
        compacted,
        from_extension,
        stamp.as_ref(),
        context,
        session,
        plugins,
        session_events,
    )
    .await
    {
        Ok(rebuilt) => {
            // A real compaction returns a NEW shared context (the loop's
            // `Arc::ptr_eq` check fires `Compaction`), and the session leaf
            // now carries this boundary: later gate/snapshot reads use the
            // LIVE session, never the pre-compaction snapshot.
            snapshot_stale.store(true, std::sync::atomic::Ordering::SeqCst);
            ThresholdOutcome::Rebuilt(rebuilt)
        }
        Err(error) => {
            // ONE persistence-failure diagnostic for every input source: the
            // entry did not land, so the context must stay the pre-compaction
            // one and the next turn retries (agent_session/compact.rs's
            // threshold persistence-failure contract).
            eprintln!("[session] threshold compaction persistence failed: {error}");
            report_threshold_compaction_failure(plugins, runtime, session_events, &error, true)
                .await;
            ThresholdOutcome::Unchanged
        }
    }
}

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
            // perf4 addendum A (paged window-vs-full-context mismatch): the
            // linear paged prompt builder puts the COMPLETE transcript in
            // `context.messages` while the manager still holds only its tail
            // window (`projected` is None). The window projection's newest
            // assistant usage describes a window-sized request, so every
            // usage-grounded estimator under-reports the request the loop is
            // about to send. The CONTENT FLOOR over the materialized messages
            // is the full request size; gate on it in both places below.
            let full_context_met = projected
                .is_none()
                .then(|| full_context_threshold_met(&context, &model, &config));
            if projected.is_none() {
                // Compaction disabled: every turn is a no-op; do not even
                // scan the context's token estimate.
                if !config.enabled {
                    return context;
                }
                let mut guard = session.lock().await;
                if let Some(manager) = guard.as_mut() {
                    if manager.is_paged() {
                        if full_context_met != Some(true) {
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
            match paged_preparation {
                PagedPreparation::Inputs(inputs) => {
                    let stamp =
                        paged_stamp.expect("paged inputs are only prepared with a capture stamp");
                    match run_threshold_compaction(
                        ThresholdInput::Paged { inputs, stamp },
                        &context,
                        &session,
                        &model,
                        &config,
                        &complete,
                        &aborted,
                        agent_retry,
                        &plugins,
                        &runtime,
                        &session_events,
                        snapshot_stale.as_ref(),
                    )
                    .await
                    {
                        ThresholdOutcome::Rebuilt(rebuilt) => return rebuilt,
                        ThresholdOutcome::Unchanged => return context,
                        ThresholdOutcome::Failed => {
                            // Never send the resident tail window as if it were
                            // the whole history after a failed paged compaction.
                            if let Some(full) = widen_paged_context(&session, &context).await {
                                return full;
                            }
                            return context;
                        }
                        // The prefix holds a `context_edit`: fall through to the
                        // widened pipeline below, which runs its own gate and
                        // lifecycle pair.
                        ThresholdOutcome::WidenAndRetry => {}
                    }
                }
                PagedPreparation::Skip => {
                    // Nothing ran: the trigger never fired, so the no-op stays
                    // silent (upstream emits no lifecycle events for a
                    // threshold that is not met).
                    if let Some(full) = widen_paged_context(&session, &context).await {
                        return full;
                    }
                    return context;
                }
                PagedPreparation::Failed(error) => {
                    // A pre-check projection failure: no start frame was
                    // emitted, so the extension failure event alone reports it.
                    report_threshold_compaction_failure(
                        &plugins,
                        &runtime,
                        &session_events,
                        &error,
                        false,
                    )
                    .await;
                    // Never send the resident tail window as if it were the
                    // whole history after a failed paged compaction.
                    if let Some(full) = widen_paged_context(&session, &context).await {
                        return full;
                    }
                    return context;
                }
                // Not a paged session at capture: the widened fallback below is
                // a no-op and the resident pipeline runs.
                PagedPreparation::Resident => {}
            }
            // A PAGED session reaching the resident pipeline (a prefix
            // `context_edit`): the live context is a tail window, so widening
            // first and running the pipeline over the FULL projection is the
            // only correct fallback — this costs the resident transcript,
            // which is exactly why the paged path exists.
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
                // pipeline's estimator+gate pair over the full projection): a
                // run that does not trigger stays SILENT, exactly like the
                // resident path below.
                let metas = compaction::ProjectionEntryMeta::from_projection(&projection.entries);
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
                // Nothing to compact (the keep-recent window covers the whole
                // widened transcript) is a no-op, not a run: the same silent
                // return the resident path takes (upstream's threshold flow
                // checks the preparation before it emits `compaction_start`).
                let prepared = match compaction::prepare_compaction_refs(&refs, &branch, &config) {
                    Some(prepared) => prepared,
                    None => return context,
                };
                return match run_threshold_compaction(
                    ThresholdInput::Borrowed(prepared),
                    &context,
                    &session,
                    &model,
                    &config,
                    &complete,
                    &aborted,
                    agent_retry,
                    &plugins,
                    &runtime,
                    &session_events,
                    snapshot_stale.as_ref(),
                )
                .await
                {
                    ThresholdOutcome::Rebuilt(rebuilt) => rebuilt,
                    // A borrowed run never reports `Failed`/`WidenAndRetry`;
                    // cancel, summarizer error and a persistence failure all
                    // keep the original context.
                    _ => context,
                };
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
            //
            // The paged linear prompt path (perf4 addendum A) materialized the
            // COMPLETE transcript into `context.messages` while the manager
            // kept its tail window resident (`projected` is None). There the
            // window projection cannot see the skipped prefix — its newest
            // assistant usage describes a window-sized request — so the
            // usage-grounded estimators under-report the request the loop is
            // about to send. Gate on the CONTENT FLOOR of the full materialized
            // messages instead; the window-shaped `PagedCompactionInputs` gate
            // above skips exactly this case.
            let threshold_met = match full_context_met {
                Some(met) => met,
                None => print_compaction_threshold_met(
                    &refs,
                    branch,
                    &context.messages,
                    context.system_prompt.as_deref(),
                    context.tools.as_deref(),
                    &model,
                    &config,
                ),
            };
            if !threshold_met {
                return context;
            }
            let prepared = match compaction::prepare_compaction_refs(&refs, branch, &config) {
                Some(prepared) => prepared,
                None => return context,
            };
            // The one threshold pipeline (shared with the widened and paged
            // sources): `compaction_start` through the persisted entry, with
            // identical error handling for every input source.
            match run_threshold_compaction(
                ThresholdInput::Borrowed(prepared),
                &context,
                &session,
                &model,
                &config,
                &complete,
                &aborted,
                agent_retry,
                &plugins,
                &runtime,
                &session_events,
                snapshot_stale.as_ref(),
            )
            .await
            {
                ThresholdOutcome::Rebuilt(rebuilt) => rebuilt,
                _ => context,
            }
        })
    })
}
#[cfg(test)]
mod threshold_pipeline_tests {
    use super::*;
    use crate::agent_session::SessionEvent;
    use crate::session_manager::{AppendFailure, FileEntry, SessionManager};
    use pir_ai_types::{
        AbortSignal, AssistantMessage, ContentBlock, Context, Message, Model, ModelCost,
        ModelCostRates, StopReason, TextContent, Usage, UserMessage, UserRole,
    };
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::{Arc, Mutex};

    fn test_model(context_window: u64) -> Model {
        Model {
            id: "test-model".into(),
            name: "Test Model".into(),
            api: "openai-completions".into(),
            provider: "test".into(),
            base_url: "http://localhost".into(),
            reasoning: false,
            thinking_level_map: None,
            input: vec!["text".into()],
            cost: ModelCost {
                rates: ModelCostRates {
                    input: 0.0,
                    output: 0.0,
                    cache_read: 0.0,
                    cache_write: 0.0,
                },
                tiers: Vec::new(),
            },
            context_window,
            max_tokens: 4_096,
            sampling_params: None,
            headers: None,
            thinking_token_budget_field: None,
            input_limits: None,
            prompt_cache: None,
            sampling_params_by_thinking_level: None,
            model_type: None,
            compat: None,
        }
    }

    fn fake_complete() -> Arc<compaction::CompleteFn> {
        Arc::new(Box::new(|_context: Context| {
            Box::pin(async move {
                Ok(AssistantMessage {
                    api: "openai-completions".to_owned(),
                    provider: "test".to_owned(),
                    model: "test-model".to_owned(),
                    content: vec![ContentBlock::Text(TextContent {
                        text: "PIPELINE SUMMARY".to_owned(),
                        text_signature: None,
                    })],
                    stop_reason: StopReason::Stop,
                    usage: Usage {
                        total_tokens: 5,
                        ..Usage::default()
                    },
                    timestamp: 1,
                    ..AssistantMessage::default()
                })
            })
        }))
    }

    fn temp_dir(label: &str) -> std::path::PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "pir-threshold-pipeline-{label}-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|elapsed| elapsed.as_nanos())
                .unwrap_or(0)
        ));
        std::fs::create_dir_all(&dir).expect("temp dir");
        dir
    }

    /// A file-backed transcript with real persisted turns, optionally reopened
    /// through the paged (tail-window) reader.
    fn file_session(dir: &std::path::Path, paged: bool) -> SessionManager {
        let mut manager = SessionManager::create("C:\\repo", dir).expect("create session");
        for turn in 0..8 {
            manager
                .append_message(Message::User(UserMessage {
                    role: UserRole::User,
                    content: vec![ContentBlock::Text(TextContent {
                        text: format!("turn {turn}\n{}", "pipeline payload line\n".repeat(2048)),
                        text_signature: None,
                    })],
                    tools_added: None,
                    tools_removed: None,
                    sections: None,
                    timestamp: 1,
                }))
                .expect("append fixture turn");
        }
        let path = manager.path().to_path_buf();
        drop(manager);
        if paged {
            // The window has to retain MORE turns than the keep-recent window
            // keeps, otherwise `prepare_compaction_refs_with_keep` finds
            // "nothing to compact" and the paged attempt never reaches the
            // persistence step this test pins (each fixture turn is ~43 KiB).
            SessionManager::open_paged(&path, 256 * 1024, 8).expect("open paged fixture")
        } else {
            SessionManager::open(&path).expect("open fixture")
        }
    }

    fn config() -> CompactionConfig {
        CompactionConfig {
            enabled: true,
            reserve_tokens: 1,
            keep_recent_tokens: 1,
        }
    }

    async fn arm_append_failure(session: &SharedSession) {
        let mut guard = session.lock().await;
        guard
            .as_mut()
            .expect("session")
            .fail_next_append_for_test(AppendFailure::BeforeWrite);
    }

    /// Every threshold input source must end in the ONE persistence-failure
    /// arm: the pre-compaction context is kept, nothing is persisted, and the
    /// same `compaction_start` + `compaction_end{errorMessage}` pair is emitted
    /// (the arm that also prints `threshold compaction persistence failed`).
    ///
    /// The paged source reaches that arm too: its summarize step runs first
    /// and, once it succeeds, the same `apply_print_compaction_result`
    /// persistence call fails on the armed append — so all three sources
    /// return `Unchanged` here. (A paged attempt that fails BEFORE persistence
    /// returns `Failed` instead; that is a different path and not what this
    /// helper pins.)
    #[allow(clippy::too_many_arguments)] // the helper pins the real 8-argument call shape
    async fn assert_shared_persistence_failure(
        source: &str,
        input: ThresholdInput<'_>,
        context: &Arc<Context>,
        session: &SharedSession,
        model: &Model,
        config: &CompactionConfig,
        complete: &Arc<compaction::CompleteFn>,
        snapshot_stale: &AtomicBool,
    ) {
        let frames: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
        let sink: PrintSessionEventSink = {
            let frames = Arc::clone(&frames);
            Arc::new(move |event| {
                let label = match event {
                    SessionEvent::CompactionStart { .. } => "start".to_owned(),
                    SessionEvent::CompactionEnd { error_message, .. } => {
                        format!("end {error_message:?}")
                    }
                    _ => "other".to_owned(),
                };
                frames
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .push(label);
            })
        };
        let aborted: Option<AbortSignal> = None;
        let plugins: Option<Arc<PluginHost>> = None;
        let runtime: Option<crate::extensions::ExtensionHandle> = None;
        let outcome = run_threshold_compaction(
            input,
            context,
            session,
            model,
            config,
            complete,
            &aborted,
            None,
            &plugins,
            &runtime,
            &Some(sink),
            snapshot_stale,
        )
        .await;
        assert!(
            matches!(outcome, ThresholdOutcome::Unchanged),
            "{source}: a persistence failure keeps the pre-compaction context"
        );
        assert!(
            !snapshot_stale.load(Ordering::SeqCst),
            "{source}: no rebuilt-context snapshot is published"
        );
        let labels = frames
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone();
        assert_eq!(
            labels,
            vec![
                "start".to_owned(),
                // The shared failure frame carries upstream's
                // `Auto-compaction failed: ` prefix (`compaction_end_failure`),
                // the same text `agent_session/compact.rs` emits.
                "end Some(\"Auto-compaction failed: injected session append failure\")".to_owned()
            ],
            "{source}: every source closes the pair with the same failure"
        );
        let guard = session.lock().await;
        let persisted = guard
            .as_ref()
            .expect("session")
            .entries()
            .iter()
            .filter(|entry| matches!(&**entry, FileEntry::Compaction(_)))
            .count();
        assert_eq!(
            persisted, 0,
            "{source}: the failed append must not leave a compaction entry"
        );
    }

    #[tokio::test(flavor = "current_thread")]
    async fn resident_source_hits_the_shared_persistence_failure() {
        let dir = temp_dir("resident");
        let manager = file_session(&dir, false);
        assert!(!manager.is_paged());
        let projection = manager.build_session_projection().expect("projection");
        let context = Arc::new(Context {
            system_prompt: None,
            messages: projection.messages,
            tools: None,
        });
        let metas = manager.projection_entry_meta();
        let branch = manager.branch_path_meta(None);
        let refs = compaction::projection_cut_refs(&metas, &context.messages);
        let config = config();
        let prepared =
            compaction::prepare_compaction_refs(&refs, &branch, &config).expect("cut plan");
        let session: SharedSession = Arc::new(tokio::sync::Mutex::new(Some(manager)));
        arm_append_failure(&session).await;
        let model = test_model(7_000);
        let complete = fake_complete();
        let snapshot_stale = AtomicBool::new(false);
        assert_shared_persistence_failure(
            "resident",
            ThresholdInput::Borrowed(prepared),
            &context,
            &session,
            &model,
            &config,
            &complete,
            &snapshot_stale,
        )
        .await;
        let _ = std::fs::remove_dir_all(dir);
    }

    #[tokio::test(flavor = "current_thread")]
    async fn widened_source_hits_the_shared_persistence_failure() {
        let dir = temp_dir("widened");
        let mut manager = file_session(&dir, true);
        assert!(
            manager.is_paged(),
            "the fixture must start as a tail window"
        );
        manager.widen_to_full().expect("widen the paged fixture");
        // The widened caller prepares from the FULL projection it just
        // materialized — the same borrowed input shape as the resident path.
        let projection = manager.build_session_projection().expect("projection");
        let context = Arc::new(Context {
            system_prompt: None,
            messages: projection.messages,
            tools: None,
        });
        let metas = manager.projection_entry_meta();
        let branch = manager.branch_path_meta(None);
        let refs = compaction::projection_cut_refs(&metas, &context.messages);
        let config = config();
        let prepared =
            compaction::prepare_compaction_refs(&refs, &branch, &config).expect("cut plan");
        let session: SharedSession = Arc::new(tokio::sync::Mutex::new(Some(manager)));
        arm_append_failure(&session).await;
        let model = test_model(7_000);
        let complete = fake_complete();
        let snapshot_stale = AtomicBool::new(false);
        assert_shared_persistence_failure(
            "widened",
            ThresholdInput::Borrowed(prepared),
            &context,
            &session,
            &model,
            &config,
            &complete,
            &snapshot_stale,
        )
        .await;
        let _ = std::fs::remove_dir_all(dir);
    }

    #[tokio::test(flavor = "current_thread")]
    async fn windowed_inputs_hit_the_shared_persistence_failure() {
        let dir = temp_dir("windowed");
        let manager = file_session(&dir, true);
        assert!(manager.is_paged(), "the fixture must keep a tail window");
        let stamp = PagedStamp {
            session_id: manager.id().to_owned(),
            session_file: manager.session_file().map(std::path::Path::to_path_buf),
            leaf_id: manager.leaf_id().map(str::to_owned),
        };
        let inputs = compaction::paged::PagedCompactionInputs::capture(
            &manager,
            compaction::paged::PagedRequestPrompt::default(),
        )
        .expect("capture paged inputs");
        let projection = manager.build_session_projection().expect("projection");
        let context = Arc::new(Context {
            system_prompt: None,
            messages: projection.messages,
            tools: None,
        });
        let session: SharedSession = Arc::new(tokio::sync::Mutex::new(Some(manager)));
        arm_append_failure(&session).await;
        let config = config();
        let model = test_model(7_000);
        let complete = fake_complete();
        let snapshot_stale = AtomicBool::new(false);
        assert_shared_persistence_failure(
            "windowed",
            ThresholdInput::Paged { inputs, stamp },
            &context,
            &session,
            &model,
            &config,
            &complete,
            &snapshot_stale,
        )
        .await;
        let _ = std::fs::remove_dir_all(dir);
    }
}
