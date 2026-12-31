#![allow(clippy::items_after_test_module)] // the tests sit next to the code they pin

use super::*;

/// Whether a settling print run should wait for in-flight background calls and
/// give the model one more turn to consume a late completion. Extracted as a
/// pure function so every guard is unit-testable without driving the run loop.
#[doc(hidden)]
pub fn should_replay_background(
    aborted: bool,
    termination_requested: bool,
    in_flight: usize,
    settle_iterations: usize,
) -> bool {
    !aborted
        && !termination_requested
        && in_flight > 0
        && settle_iterations < AGENT_BEFORE_SETTLE_CONTINUATION_CAP
}

// The compaction threshold/config adapters are ENGINE functions
// (`crate::agent_session::{threshold_model_for, settings_compaction_config}`);
// print imports them directly instead of re-exporting them here (rv-core-a
// P3: the print module must not be a second public home for engine policy).

/// The print host's out-of-loop session-event sink: every compaction
/// lifecycle frame (`compaction_start` / `compaction_end`) is written through
/// this closure. JSON mode installs [`json_session_event_sink`] — the stdout
/// frame writer [`crate::coding_agent::json::print_session_event`] the
/// transport retry observers above already use — and text mode installs
/// `None`, so a text print run emits no session events (upstream text print
/// mode is silent). Public for tests/, which record the frames instead of
/// writing stdout.
pub type PrintSessionEventSink = Arc<dyn Fn(&SessionEvent) + Send + Sync>;

/// Ordered bridge from the print host's synchronous SessionEvent sink to the
/// plugin faces. A dedicated thread owns a small current-thread runtime so the
/// sink never blocks the print run (and never re-enters the print runtime),
/// while events are dispatched in emission order.
pub(super) struct PrintPluginSessionBridge {
    pub(super) tx: std::sync::mpsc::SyncSender<SessionEvent>,
}

impl PrintPluginSessionBridge {
    pub(crate) fn new(plugins: Arc<PluginHost>) -> Self {
        let (tx, rx) = std::sync::mpsc::sync_channel::<SessionEvent>(256);
        let spawned = std::thread::Builder::new()
            .name("pir-print-session-events".to_owned())
            .spawn(move || {
                let runtime = match tokio::runtime::Builder::new_current_thread()
                    .enable_all()
                    .build()
                {
                    Ok(runtime) => runtime,
                    Err(error) => {
                        eprintln!("[ext] print session-event bridge runtime failed: {error}");
                        return;
                    }
                };
                runtime.block_on(async move {
                    while let Ok(event) = rx.recv() {
                        crate::agent_session::dispatch_session_event_to_plugins(
                            &plugins, &event, true,
                        )
                        .await;
                    }
                });
            });
        if let Err(error) = spawned {
            eprintln!("[ext] print session-event bridge thread failed: {error}");
        }
        Self { tx }
    }

    pub(crate) fn send(&self, event: &SessionEvent) {
        if self.tx.try_send(event.clone()).is_err() {
            crate::ext_diag!("[ext] print session-event bridge queue full; event dropped");
        }
    }
}

/// Build the print host's SessionEvent sink: JSON mode writes stdout frames,
/// every plugin host receives the same events through the ordered bridge, and
/// TEXT mode surfaces one human-readable line for the compaction block
/// (perf4 addendum B: the same run was visible in JSON at 942 ms but printed
/// nothing for the whole summarizer wait).
pub(super) fn print_session_event_sink(
    mode: OutputMode,
    plugins: Option<&Arc<PluginHost>>,
) -> Option<PrintSessionEventSink> {
    let json_sink = (mode == OutputMode::Json).then(json_session_event_sink);
    let text_notice: Option<PrintSessionEventSink> = (mode != OutputMode::Json).then(|| {
        Arc::new(|event: &SessionEvent| {
            if let Some(notice) = text_compaction_notice(event) {
                // Diagnostics go to stderr: stdout carries the answer in
                // text mode. The module's fallible `eprintln!` drops the line
                // instead of panicking on a closed stderr.
                eprintln!("{notice}");
            }
        }) as PrintSessionEventSink
    });
    let plugin_bridge =
        plugins.map(|plugins| Arc::new(PrintPluginSessionBridge::new(Arc::clone(plugins))));
    if json_sink.is_none() && plugin_bridge.is_none() && text_notice.is_none() {
        return None;
    }
    Some(Arc::new(move |event: &SessionEvent| {
        if let Some(json_sink) = &json_sink {
            json_sink(event);
        }
        if let Some(text_notice) = &text_notice {
            text_notice(event);
        }
        if let Some(plugin_bridge) = &plugin_bridge {
            plugin_bridge.send(event);
        }
    }))
}

/// The JSON-mode sink: the print host's stdout session-event frame writer
/// (see [`crate::coding_agent::json::print_session_event`]).
pub fn json_session_event_sink() -> PrintSessionEventSink {
    Arc::new(crate::coding_agent::json::print_session_event)
}

/// Emit one compaction lifecycle frame to the installed sink. A `None` sink
/// (text mode) is silent — there is no other surface for these frames.
pub(super) fn emit_compaction_event(sink: &Option<PrintSessionEventSink>, event: SessionEvent) {
    if let Some(sink) = sink {
        sink(&event);
    }
}

/// Report a failed threshold compaction: the matching `compaction_end` frame
/// (when the run had emitted its `compaction_start` — `started`) followed by
/// the extension `session_compact_failed` event (only when a handler exists,
/// upstream's `hasHandlers` gate). This is agent_session's catch order
/// (`compaction_end` first, then the extension event,
/// agent-session.ts:3272-3296; `agent_session/compact.rs`'s
/// `emit_threshold_compaction_persistence_failure`).
pub(super) async fn report_threshold_compaction_failure(
    plugins: &Option<Arc<PluginHost>>,
    runtime: &Option<crate::extensions::ExtensionHandle>,
    session_events: &Option<PrintSessionEventSink>,
    error: &str,
    started: bool,
) {
    if started {
        emit_compaction_event(session_events, compaction_end_failure(error));
    }
    crate::agent_session::emit_session_compact_failed(
        plugins.as_deref(),
        runtime.as_ref(),
        "threshold",
        Some(&format!("Auto-compaction failed: {error}")),
        false,
        false,
        false,
    )
    .await;
}

/// Report an extension-cancelled threshold compaction: the matching terminal
/// `compaction_end` (aborted, no errorMessage) followed by
/// `session_compact_failed`, exactly the AgentSession threshold-cancel order.
pub(super) async fn report_threshold_compaction_cancel(
    plugins: &Option<Arc<PluginHost>>,
    runtime: &Option<crate::extensions::ExtensionHandle>,
    session_events: &Option<PrintSessionEventSink>,
) {
    emit_compaction_event(
        session_events,
        SessionEvent::CompactionEnd {
            reason: "threshold",
            result: None,
            aborted: true,
            will_retry: false,
            error_message: None,
        },
    );
    crate::agent_session::emit_session_compact_failed(
        plugins.as_deref(),
        runtime.as_ref(),
        "threshold",
        None,
        true,
        false,
        false,
    )
    .await;
}

/// The session identity a paged compaction was captured from (see the paged
/// fast path in [`print_compaction_hook`]). The provider call runs with the
/// shared session lock RELEASED; this stamp is re-checked before the
/// compaction entry is appended.
pub(super) struct PagedStamp {
    pub(super) session_id: String,
    pub(super) session_file: Option<PathBuf>,
    pub(super) leaf_id: Option<String>,
}

/// Whether a paged compaction captured at `stamp` may still be committed to
/// `session`: same session identity/file, and the captured leaf still lies on
/// the current leaf path. Appends that landed during the summarizer keep the
/// captured leaf an ancestor of the new leaf (valid: their messages stay in
/// the retained tail); a session switch or a branch move off the captured
/// path invalidates the plan and the entry is NOT appended.
pub(super) fn paged_compaction_target_valid(
    session: &crate::session_manager::SessionManager,
    stamp: &PagedStamp,
) -> bool {
    if session.id() != stamp.session_id.as_str() {
        return false;
    }
    if session.session_file() != stamp.session_file.as_deref() {
        return false;
    }
    match stamp.leaf_id.as_deref() {
        None => true,
        Some(leaf) => session
            .branch_path_meta(None)
            .iter()
            .any(|entry| entry.id.as_deref() == Some(leaf)),
    }
}

/// `compaction_start` for a threshold run (upstream `_runAutoCompaction`
/// `_emit({type: "compaction_start", reason: "threshold"})`).
pub(super) fn compaction_start_frame() -> SessionEvent {
    SessionEvent::CompactionStart {
        reason: "threshold",
    }
}

/// The successful `compaction_end`: the upstream wire `CompactionResult`
/// ([`print_compaction_result_wire`]) with `estimatedTokensAfter` estimated
/// from the rebuilt context.
pub(super) fn compaction_end_success(
    result: &compaction::CompactionResult,
    rebuilt_messages: &[Message],
) -> SessionEvent {
    SessionEvent::CompactionEnd {
        reason: "threshold",
        result: Some(print_compaction_result_wire(
            result,
            compaction::estimate_context_tokens(rebuilt_messages).tokens,
        )),
        aborted: false,
        will_retry: false,
        error_message: None,
    }
}

/// The failed `compaction_end`: upstream's `Auto-compaction failed: …`
/// message (agent_session's threshold hook uses the same text), `result`
/// absent.
pub(super) fn compaction_end_failure(error: impl std::fmt::Display) -> SessionEvent {
    SessionEvent::CompactionEnd {
        reason: "threshold",
        result: None,
        aborted: false,
        will_retry: false,
        error_message: Some(format!("Auto-compaction failed: {error}")),
    }
}

/// The wire `CompactionResult` object for a `compaction_end` frame
/// (agent_session `compaction_result_wire`, upstream `CompactionResult`):
/// summary / firstKeptEntryId / tokensBefore / estimatedTokensAfter / usage /
/// details.
pub(super) fn print_compaction_result_wire(
    result: &compaction::CompactionResult,
    estimated_tokens_after: u64,
) -> serde_json::Value {
    serde_json::json!({
        "summary": result.summary,
        "firstKeptEntryId": result.first_kept_entry_id,
        "tokensBefore": result.tokens_before,
        "estimatedTokensAfter": estimated_tokens_after,
        "usage": serde_json::to_value(result.usage).unwrap_or(serde_json::Value::Null),
        "details": print_compaction_details(result),
    })
}

/// The threshold gate over a borrowed cut basis — the resident pipeline's own
/// rule (upstream `_checkCompaction`), shared with the widened fallback:
/// projected tokens when a compaction boundary/context edit makes the plain
/// usage unreliable, the plain message-list estimate otherwise. Both branches
/// estimate the FULL request: a transcript without a usage record also pays
/// for `system_prompt` and `tools`, which live outside `messages`.
pub(super) fn print_compaction_threshold_met(
    refs: &[compaction::CutEntryRef<'_>],
    branch: &[compaction::PathEntryMeta],
    messages: &[Message],
    system_prompt: Option<&str>,
    tools: Option<&[pir_ai_types::Tool]>,
    model: &pir_ai_types::Model,
    config: &CompactionConfig,
) -> bool {
    let plain_estimate = branch.is_empty() && refs.iter().all(|entry| !entry.is_compaction());
    let context_tokens = if plain_estimate {
        compaction::estimate_request_messages_tokens(messages, system_prompt, tools).tokens
    } else {
        compaction::estimate_request_projected_context_tokens(refs, branch, system_prompt, tools)
            .tokens
    };
    compaction::should_compact_tokens(context_tokens, model.context_window, config)
}

/// The threshold gate for a run whose loop context carries the COMPLETE
/// transcript while the session manager stays paged (`projected` is None).
///
/// perf4 r4 addendum A: the window projection's newest assistant usage
/// describes a window-sized request, and `estimate_*` trusts that usage, so
/// both the paged gate and the resident estimator reported ~7 250 tokens for a
/// real ~220 000-token request (`valid-40k`) and compaction never fired. The
/// content FLOOR over the materialized message list ignores the stale usage
/// and measures what the request actually sends.
pub(super) fn full_context_threshold_met(
    context: &pir_ai_types::Context,
    model: &pir_ai_types::Model,
    config: &CompactionConfig,
) -> bool {
    let tokens = compaction::estimate_request_messages_tokens_floor(
        &context.messages,
        context.system_prompt.as_deref(),
        context.tools.as_deref(),
    );
    compaction::should_compact_tokens(tokens, model.context_window, config)
}

/// The text-mode compaction notice (perf4 r4 addendum B): the JSON sink
/// surfaces `compaction_start` before the summarizer block, while text mode
/// printed nothing until the summary returned. One line on stderr names the
/// wait.
pub(super) const TEXT_COMPACTION_START_NOTICE: &str =
    "[session] compacting conversation (context threshold reached)...";

/// The text line to print for `event`, if any.
pub(super) fn text_compaction_notice(event: &SessionEvent) -> Option<&'static str> {
    matches!(event, SessionEvent::CompactionStart { .. }).then_some(TEXT_COMPACTION_START_NOTICE)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn model() -> pir_ai_types::Model {
        pir_ai_types::Model {
            id: "mock-model".into(),
            name: "Mock".into(),
            api: "openai-completions".into(),
            provider: "mock".into(),
            base_url: "http://localhost".into(),
            reasoning: false,
            thinking_level_map: None,
            input: vec!["text".into()],
            cost: pir_ai_types::ModelCost {
                rates: pir_ai_types::ModelCostRates {
                    input: 0.0,
                    output: 0.0,
                    cache_read: 0.0,
                    cache_write: 0.0,
                },
                tiers: Vec::new(),
            },
            context_window: 128_000,
            max_tokens: 8_192,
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

    fn config() -> CompactionConfig {
        CompactionConfig {
            enabled: true,
            reserve_tokens: 16_384,
            keep_recent_tokens: 20_000,
        }
    }

    fn user_text(len: usize) -> pir_ai_types::Message {
        pir_ai_types::Message::User(pir_ai_types::UserMessage {
            role: pir_ai_types::UserRole::User,
            content: vec![pir_ai_types::ContentBlock::Text(
                pir_ai_types::TextContent {
                    text: "x".repeat(len),
                    text_signature: None,
                },
            )],
            tools_added: None,
            tools_removed: None,
            timestamp: 1,
            sections: None,
        })
    }

    /// The perf4 `valid-40k` shape: a ~220k-token full transcript whose LAST
    /// assistant usage (5 495 tokens) came from a window-sized request. The
    /// usage-grounded gate under-reports and never fires; the content-floor
    /// gate over the full materialized list fires.
    #[test]
    fn full_context_gate_ignores_a_stale_window_sized_usage() {
        let stale_usage = pir_ai_types::AssistantMessage {
            stop_reason: pir_ai_types::StopReason::Stop,
            // Newer than the user message so the usage is not vetted out by
            // the prefix-timestamp rule.
            timestamp: 2,
            usage: pir_ai_types::Usage {
                input: 369,
                output: 6,
                cache_read: 5_120,
                total_tokens: 5_495,
                ..Default::default()
            },
            ..Default::default()
        };
        let big = pir_ai_types::Context {
            system_prompt: Some("prompt".into()),
            messages: vec![
                user_text(880_000), // ~220 000 pi tokens
                pir_ai_types::Message::Assistant(stale_usage),
            ],
            tools: None,
        };
        assert!(
            !compaction::should_compact(&big, &model(), &config()),
            "the usage-grounded estimator must reproduce the under-report"
        );
        assert!(
            full_context_threshold_met(&big, &model(), &config()),
            "the full-context content floor must fire for a ~220k-token request"
        );

        let small = pir_ai_types::Context {
            system_prompt: Some("prompt".into()),
            messages: vec![user_text(40_000)], // ~10 000 tokens
            tools: None,
        };
        assert!(!full_context_threshold_met(&small, &model(), &config()));
    }

    /// Only `compaction_start` prints the text-mode notice.
    #[test]
    fn text_notice_is_emitted_for_compaction_start_only() {
        let start = SessionEvent::CompactionStart {
            reason: "threshold",
        };
        assert_eq!(
            text_compaction_notice(&start),
            Some(TEXT_COMPACTION_START_NOTICE)
        );
        let end = SessionEvent::CompactionEnd {
            reason: "threshold",
            result: None,
            aborted: false,
            will_retry: false,
            error_message: None,
        };
        assert_eq!(text_compaction_notice(&end), None);
    }
}

/// Build the print host's loop compaction hook (agent_session
/// `compaction_hook`, threshold reason): when the trigger fires, the cut point
/// is computed over the projection snapshot plus the run's newer messages, the
/// extension `session_before_compact` event may cancel or replace the run, and
/// otherwise the summarizer call(s) run against the threshold model. On
/// success the compaction entry is appended to session storage with the cut
/// point as `firstKeptEntryId`, `session_compact` is emitted, and the
/// `compaction_end` session event closes the pair. Failure returns the original
/// context unchanged (the run continues un-compacted) and reports the failure
/// to extensions as `session_compact_failed` (reason `threshold`), the same
/// event agent_session's hook emits.
///
/// The snapshot is the cut basis only while no compaction succeeded in this
/// run. A successful compaction rebuilds the context (`[summary, retained
/// tail]`) and moves the session leaf onto the compaction entry, so the next
/// threshold trigger of the SAME run re-reads the live session's per-entry
/// metadata and leaf-path metadata (metadata only; no second materialization
/// of the conversation) — `agent_session/compact.rs`'s `snapshot_stale` rule.
/// Without it, a second compaction zips the pre-compaction entry counts/ids
/// against the rebuilt context and persists a `firstKeptEntryId` from before
/// the earlier boundary (or `None`, which self-retains and drops the newest
/// kept messages).
///
/// Session-event parity (upstream `_runAutoCompaction("threshold")`): every
/// run that starts emits `compaction_start {reason: "threshold"}` through
/// `session_events`, and every outcome emits its matching `compaction_end` —
/// the wire result on success, `aborted: false, willRetry: false,
/// errorMessage: Some(..)` on failure. A run that never starts (threshold
/// unmet, nothing to compact) emits NOTHING: in particular the paged fast
/// path's `ThresholdNotMet` no-op stays silent, which is why its trigger is
/// checked before the call ([`compaction::paged::threshold_met`]).
///
/// The summarizer's own single retry is a separate budget: each summarizer
/// pipeline runs inside [`with_threshold_compaction_retry_events`], so a
/// dropped summarizer stream emits the upstream `summarization_retry_*`
/// lifecycle (source `compaction`, reason `threshold`) between the
/// `compaction_start` / `compaction_end` pair. A run without a retry emits no
/// `summarization_retry_*` frame at all.
/// Rebuild a complete context after a paged compaction attempt failed.
/// The live context is normally the resident tail window; sending it as the
/// "full" history would silently drop the skipped prefix. Returns `None` when
/// the session is not paged (the caller then has a complete resident context).
pub(super) async fn widen_paged_context(
    session: &SharedSession,
    context: &pir_ai_types::Context,
) -> Option<Arc<pir_ai_types::Context>> {
    let projection = {
        let mut guard = session.lock().await;
        let session = guard.as_mut()?;
        if !session.is_paged() {
            return None;
        }
        if let Err(error) = session.widen_to_full() {
            eprintln!("[session] paged widening failed: {error}");
            return None;
        }
        session.build_session_projection().ok()
    };
    let projection = projection?;
    Some(Arc::new(pir_ai_types::Context {
        system_prompt: context.system_prompt.clone(),
        messages: projection.messages,
        tools: context.tools.clone(),
    }))
}

/// The persisted `CompactionEntry` wire shape for a `session_compact` payload
/// (`None` when the run has no storage or the entry id is unknown).
pub(super) async fn print_compaction_entry_wire(
    session: &SharedSession,
    entry_id: Option<&str>,
) -> Option<JsonValue> {
    let entry_id = entry_id?;
    let guard = session.lock().await;
    let entry = guard.as_ref()?.entry(entry_id)?;
    serde_json::to_value(entry).ok()
}

/// Persist one successful threshold compaction and publish its full success
/// surface: the extension `session_compact` event (with the persisted
/// `compactionEntry`) followed by the `compaction_end` session event — the
/// same order `agent_session/compact.rs` uses. A storage append failure is
/// returned to the caller, which keeps the pre-compaction context.
///
/// `stamp` covers the paged source: its summarizer ran over a captured tail
/// window, so the append must not land on a session that was replaced or
/// whose leaf left the captured branch since. A stamped call whose session was
/// detached is also a failure (the paged fast path only exists for a
/// file-backed session); an unstamped call with no storage is a legitimate
/// in-memory run and reports no entry.
pub(super) async fn apply_print_compaction_result(
    compacted: compaction::CompactionResult,
    from_extension: bool,
    stamp: Option<&PagedStamp>,
    context: &Arc<Context>,
    session: &SharedSession,
    plugins: &Option<Arc<PluginHost>>,
    session_events: &Option<PrintSessionEventSink>,
) -> Result<Arc<Context>, String> {
    let appended_entry_id = {
        let mut guard = session.lock().await;
        match guard.as_mut() {
            Some(manager) => {
                if let Some(stamp) = stamp {
                    if !paged_compaction_target_valid(manager, stamp) {
                        return Err(
                            "session changed during paged compaction; the compaction entry \
                             was not persisted"
                                .to_owned(),
                        );
                    }
                }
                Some(
                    manager
                        .append_compaction_with_usage(
                            compacted.summary.clone(),
                            compacted.first_kept_entry_id.as_deref(),
                            compacted.tokens_before,
                            Some(print_compaction_details(&compacted)),
                            Some(compacted.usage),
                            from_extension,
                        )
                        .map_err(|error| error.to_string())?,
                )
            }
            None if stamp.is_some() => {
                return Err(
                    "session storage was detached during paged compaction; the compaction \
                     entry was not persisted"
                        .to_owned(),
                );
            }
            None => None,
        }
    };
    let rebuilt = Arc::new(compaction::rebuilt_context(context, &compacted));
    let estimated_tokens_after = compaction::estimate_context_tokens(&rebuilt.messages).tokens;
    // No plugin host means `emit_session_compact_success` returns immediately;
    // do not serialize the compaction entry (which carries the full system
    // message/tool declarations) and the wire result on that path.
    if plugins.is_some() {
        crate::agent_session::emit_session_compact_success(
            plugins.as_deref(),
            "threshold",
            print_compaction_result_wire(&compacted, estimated_tokens_after),
            print_compaction_entry_wire(session, appended_entry_id.as_deref()).await,
            from_extension,
        )
        .await;
    }
    emit_compaction_event(
        session_events,
        compaction_end_success(&compacted, &rebuilt.messages),
    );
    Ok(rebuilt)
}

/// Dispatch `session_before_compact` for the print threshold hook through the
/// shared AgentSession adapter. `Proceed` when no handler exists (the common
/// case: no branch read, no payload built).
pub(super) async fn dispatch_print_before_compact(
    plugins: &Option<Arc<PluginHost>>,
    preparation: &compaction::BorrowedCompactionPreparation<'_>,
    session: &SharedSession,
    aborted: bool,
) -> crate::agent_session::BeforeCompactDecision {
    let Some(plugins) = plugins.as_ref() else {
        return crate::agent_session::BeforeCompactDecision::Proceed;
    };
    if !plugins.has_handlers("session_before_compact") {
        return crate::agent_session::BeforeCompactDecision::Proceed;
    }
    let branch_entries = {
        let guard = session.lock().await;
        guard
            .as_ref()
            .map(|session| session.branch_entries(None).unwrap_or_default())
            .unwrap_or_default()
    };
    crate::agent_session::dispatch_before_compact(crate::agent_session::BeforeCompactDispatch {
        plugins: Some(plugins),
        reason: "threshold",
        will_retry: false,
        custom_instructions: None,
        preparation,
        branch_entries: &branch_entries,
        aborted,
    })
    .await
}

/// The run-scoped inputs shared by every [`print_compaction_hook`] variant.
pub struct PrintCompactionInputs {
    pub config: CompactionConfig,
    pub model: pir_ai_types::Model,
    pub registry: Arc<ProviderRegistry>,
    pub api_key: Option<String>,
    pub thinking_level: pir_ai_types::ThinkingLevel,
    pub hooks: pir_ai_types::ProviderStreamHooks,
    pub session: SharedSession,
    pub projected: Option<ProjectionSnapshot>,
    pub plugins: Option<Arc<PluginHost>>,
    pub runtime: Option<crate::extensions::ExtensionHandle>,
    pub session_events: Option<PrintSessionEventSink>,
    /// The run's `settings.retry.provider.*` (upstream sdk.ts:341-352): the
    /// summarizer request carries the same transport budget as every other
    /// request of the run. `Default` keeps the transport defaults.
    pub provider_retry: crate::config::settings::ProviderRetryOverrides,
    /// The run's `settings.thinkingBudgets` (upstream sdk.ts:436): the
    /// summarizer request carries the same per-level thinking budgets as the
    /// prompt requests.
    pub thinking_budgets: Option<pir_ai_types::ThinkingBudgets>,
    /// The run's agent-level retry policy (upstream `completeSummarization`'s
    /// `retryAssistantCall(..., this._retryPolicy(), ...)`): the summarizer's
    /// own transient retries follow `settings.retry` exactly like the prompt
    /// loop. `None` means retries are disabled — one summarizer attempt.
    pub agent_retry: Option<pir_ai_types::util::AgentRetryPolicy>,
}

/// Public for tests/.
pub fn print_compaction_hook(inputs: PrintCompactionInputs) -> CompactionFn {
    print_compaction_hook_impl(inputs, None)
}

/// [`print_compaction_hook`] with the run's abort signal: the
/// `session_before_compact.signal.aborted` field reflects the live print run
/// (AgentSession's threshold path passes `compaction_aborted()`; the plain
/// wrapper keeps `false` for host-less callers/tests).
pub fn print_compaction_hook_with_signal(
    inputs: PrintCompactionInputs,
    aborted: pir_ai_types::AbortSignal,
) -> CompactionFn {
    print_compaction_hook_impl(inputs, Some(aborted))
}

/// Compaction entry `details` object: the file-operation lists persisted
/// alongside the summary (agent_session `compaction_details`).
pub(super) fn print_compaction_details(result: &compaction::CompactionResult) -> serde_json::Value {
    serde_json::json!({
        "readFiles": result.read_files,
        "modifiedFiles": result.modified_files,
    })
}
