use super::*;

pub fn event_loop_poll_timeout(work_in_flight: bool, next_deadline: Option<Duration>) -> Duration {
    event_loop_poll_timeout_with(work_in_flight, next_deadline, ACTIVE_POLL_TIMEOUT)
}

/// [`event_loop_poll_timeout`] with the active-regime base supplied by the
/// caller.
///
/// While a run STREAMS, the loop paints on the 33 ms frame cadence and delta
/// text is coalesced to one queued event per [`DELTA_QUEUE_WINDOW`]; polling
/// at the 16 ms input base then only adds wakeups that cannot produce a frame.
/// The streaming caller therefore passes [`STREAM_FRAME_INTERVAL`], while
/// every other in-flight state (dialogs, reload, countdowns, search walks)
/// keeps the 16 ms base. Console input and the worker semaphore wake the wait
/// immediately regardless of this timeout.
pub fn event_loop_poll_timeout_with(
    work_in_flight: bool,
    next_deadline: Option<Duration>,
    active: Duration,
) -> Duration {
    let base = if work_in_flight {
        active
    } else {
        IDLE_POLL_TIMEOUT
    };
    match next_deadline {
        Some(remaining) => base.min(remaining),
        None => base,
    }
}

/// Whether the working-indicator animation must advance and repaint this
/// frame (upstream `Loader`: one frame per `intervalMs`).
///
/// This is the ONLY periodic repaint source in the event loop. It stays closed
/// whenever no run is in flight (`working == false`), the indicator is hidden,
/// or a dialog owns the screen — so an idle frame is never redrawn by the
/// clock, no matter how much time passed. The frame dirty flag remains the
/// sole redraw trigger; this predicate only decides when the spinner may dirty
/// it.
pub fn working_indicator_repaint_due(
    working: bool,
    working_visible: bool,
    working_indicator_hidden: bool,
    dialog_open: bool,
    elapsed: Duration,
    interval: Duration,
) -> bool {
    working && working_visible && !working_indicator_hidden && !dialog_open && elapsed >= interval
}

// ---------------------------------------------------------------------------
// Exit / error surfaces (F2–F4; pure decision cores, regression-tested in
// tests/suites/tui_exit_surfaces.rs)
// ---------------------------------------------------------------------------

/// F3 (pure; regression-tested): see [`CtrlDAction`]. `editor_is_empty` is
/// `Editor::get_text().is_empty()` (upstream `getText().length === 0`).
pub fn ctrl_d_action(editor_is_empty: bool) -> CtrlDAction {
    if editor_is_empty {
        CtrlDAction::Exit
    } else {
        CtrlDAction::DeleteCharForward
    }
}

/// F2 (pure; regression-tested): `Error` first — the notice keeps its place in
/// the transcript — then the run-end signal.
pub fn worker_level_failure_signals() -> [WorkerFailureSignal; 2] {
    [WorkerFailureSignal::Error, WorkerFailureSignal::RunEnd]
}

/// F2 (pure; regression-tested): the worker-level "no model configured"
/// notice. The file paths name the agent dir actually in effect
/// ([`pir_core::ai::providers::agent_dir`], env-alias aware), so a custom
/// `PIR_AGENT_DIR` run is not told to edit `~/.pi/agent`, which would have no
/// effect there.
pub fn no_model_configured_message(agent_dir: &std::path::Path) -> String {
    let dir = agent_dir.display();
    format!(
        "No model selected. Run /login, or add {dir}/models.json and set defaultProvider/defaultModel in {dir}/settings.json, then use /model."
    )
}

/// F2 (pure; regression-tested): whether a worker `Error` notice must ALSO end
/// the UI's run state. A worker-level error arrives with no run in flight
/// (nothing else would ever clear the optimistic `Working` label — the spinner
/// stops with the error); an error raised INSIDE a run leaves the reset to the
/// run's own `Idle`, which every run path sends (the settled and the failed
/// outcome both end with one), so the in-run spinner keeps spinning until its
/// turn really ends.
pub fn worker_error_ends_run_state(run_in_flight: bool) -> bool {
    !run_in_flight
}

/// F4 (pure; regression-tested): the run-level error NOTICE a settled run
/// reports to the transcript, if any.
///
/// The settled assistant entry already renders the terminal `error_message`
/// (the message component prints the `Error: …` row), so a second run-level
/// notice duplicates the same error. This was observed for both aborted and
/// real provider-error runs (QA1-F04): the notice is therefore suppressed for
/// every terminal message; the message component is the single visible error.
pub fn settled_run_error_notice(
    aborted: bool,
    stop_reason: pir_core::ai::types::StopReason,
    error_message: Option<&str>,
) -> Option<String> {
    let _ = (aborted, stop_reason, error_message);
    None
}

/// F2: emit a worker-level failure — the error notice followed by the run-end
/// signal ([`worker_level_failure_signals`]).
fn emit_worker_level_failure(events: &WorkerEventSender, message: String) {
    for signal in worker_level_failure_signals() {
        let _ = events.send(match signal {
            WorkerFailureSignal::Error => WorkerEvent::Error(message.clone()),
            WorkerFailureSignal::RunEnd => WorkerEvent::Idle,
        });
    }
}

/// F2: drain the command channel of a worker that cannot run anything (no
/// model configured / the session failed to build).
///
/// The loop only ends when the UI exits (it drops the command sender — the
/// quit path), but a command that would need a run must not be swallowed
/// silently: answering it with the same worker-level failure (error notice +
/// run-end signal) keeps the UI honest — no `Working` spinner for a run that
/// will never start, and no user prompt vanishing without a trace. A `!` bash
/// also left a pending transcript block behind, so the same failure fills it
/// (`ToolCallsAborted`; a no-op for a plain prompt).
async fn drain_unrunnable_commands(
    commands: &mut tokio::sync::mpsc::Receiver<WorkerCommand>,
    events: &WorkerEventSender,
    message: String,
) {
    while let Some(command) = commands.recv().await {
        match command {
            // Prompt-shaped commands: they all need the run machinery.
            WorkerCommand::Prompt(_)
            | WorkerCommand::Steer(_)
            | WorkerCommand::FollowUp(_)
            | WorkerCommand::Bash { .. } => {
                let _ = events.send(WorkerEvent::ToolCallsAborted {
                    message: message.clone(),
                });
                emit_worker_level_failure(events, message.clone());
            }
            // A `/sessions` tab switch cannot be honored without a session
            // host: answer it so the UI keeps its outgoing transcript and
            // surfaces the reason instead of waiting on a reply that never
            // comes (the UI no longer opens the file itself).
            WorkerCommand::OpenSessionPath { switch_epoch, .. } => {
                let _ = events.send(WorkerEvent::SessionOpenFailed {
                    error: message.clone(),
                });
                let _ = events.send(WorkerEvent::SessionSwitchSettled { switch_epoch });
            }
            // Every other session switch is equally unrunnable: settle its
            // gate so the UI never stays in stale-event-drop mode.
            WorkerCommand::NewSession { switch_epoch }
            | WorkerCommand::ForkSession { switch_epoch, .. }
            | WorkerCommand::OpenSession { switch_epoch, .. }
            | WorkerCommand::ForkFromEntry { switch_epoch, .. }
            | WorkerCommand::NavigateTree { switch_epoch, .. }
            | WorkerCommand::NavigateTreeWithSummary { switch_epoch, .. }
            | WorkerCommand::Import { switch_epoch, .. } => {
                let _ = events.send(WorkerEvent::SessionSwitchSettled { switch_epoch });
            }
            _ => {}
        }
    }
}

/// F2: the UI's run-end state reset, shared by the `WorkerEvent::Idle` arm and
/// the worker-level-error rule ([`worker_error_ends_run_state`]): the working
/// label comes off (the spinner stops), a stale transport-retry countdown is
/// dropped, and the pending steering / follow-up display queues are cleared
/// (the session dequeued them, upstream clears the pending display).
pub(crate) fn end_run_state(app: &App) {
    *app.working_message
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner) = None;
    *app.retry_countdown
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner) = None;
    app.pending_steering
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .clear();
    app.pending_follow_up
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .clear();
    // Every `entry_appended` echo is emitted from the run's preamble, i.e.
    // before it settles, so anything still registered here belongs to a run
    // that never appended its prompt (aborted before the first write). A
    // leftover record would make a LATER, unrelated prompt of the same text
    // look already-painted.
    clear_submitted_echoes(&app.pending_echoes);
}

impl StatusPulse {
    /// Create a pulse wrapped in the `Arc` shared by the worker and its
    /// publisher task.
    pub fn new() -> Arc<Self> {
        Arc::new(Self::default())
    }

    /// Wake every current waiter. A signal that lands while no waiter is
    /// parked is still observed by the publisher's post-read generation
    /// check, so it cannot be lost between a snapshot read and the next await.
    pub fn signal(&self) {
        self.generation.fetch_add(1, Ordering::SeqCst);
        self.notify.notify_waiters();
    }

    /// The current generation. The publisher captures it BEFORE reading the
    /// snapshot so a signal arriving during the read/publish makes the next
    /// wait return immediately instead of sleeping over the change.
    pub fn generation(&self) -> u64 {
        self.generation.load(Ordering::SeqCst)
    }

    /// Wait until the generation moves past `observed`, or `safety` elapses.
    /// The safety timeout is the only periodic wake; it re-reads the snapshot
    /// and lets [`NativeStatusCache`] suppress an unchanged publish.
    pub async fn wait_for_change(&self, observed: u64, safety: Duration) {
        if self.generation() != observed {
            return;
        }
        let notified = self.notify.notified();
        tokio::pin!(notified);
        // Register the waiter BEFORE the second check: a signal between the
        // check and the await is then observed instead of parked forever.
        notified.as_mut().enable();
        if self.generation() != observed {
            return;
        }
        tokio::select! {
            _ = &mut notified => {}
            _ = tokio::time::sleep(safety) => {}
        }
    }
}

impl NativeStatusCache {
    pub fn new() -> Self {
        Self::default()
    }

    /// Record `next`; `true` exactly when it differs from the previous
    /// snapshot (the publisher mirrors the cell and the UI repaints only
    /// then).
    pub fn apply(&mut self, next: &[(String, String)]) -> bool {
        if self.snapshot.as_slice() == next {
            return false;
        }
        self.snapshot.clear();
        self.snapshot.extend_from_slice(next);
        true
    }

    /// The snapshot the cache currently holds.
    pub fn snapshot(&self) -> &[(String, String)] {
        &self.snapshot
    }
}

/// Translate the session's out-of-loop [`pir_core::agent_session::SessionEvent`]s
/// onto the TUI worker channel.
///
/// This is the ONE `on_session_event` subscriber the interactive worker
/// installs. It carries every event with a TUI frame consequence:
///
/// - `queue_update`: the authoritative pending steering/follow-up display;
/// - `thinking_level_changed`: the EFFECTIVE level (local apply may clamp it,
///   and extensions/RPC/phone change it out of band);
/// - `background_tool_end`: replace a settled background call's placeholder
///   through the same `ToolUpdate` path a foreground result uses;
/// - `compaction_start` / `compaction_end`: the OSC status transition plus
///   the in-editor compaction label. Both automatic (`threshold`/`overflow`)
///   and manual (`/compact`, extension `ctx.compact`) runs flow through this
///   one seam, so the manual command must not re-send the pair itself;
/// - `entry_appended`: only USER messages are forwarded. Every other visible
///   shape is already streamed by the run's `AgentEvent`s (`AssistantDone` /
///   `ToolUpdate`), and non-message entries (custom/session-info/compaction/
///   label) have their own handling or no transcript row;
/// - `session_info_changed`: the terminal title/footer/tab name, including a
///   clear (`None`) from an out-of-band caller.
///
/// Events with no TUI surface (retries ride the session's host retry notice,
/// `bash_execution_update` is streamed as a tool block, summarization retries
/// have no UI row) are ignored here.
pub(crate) fn session_event_bridge(
    events: WorkerEventSender,
    pulse: Arc<StatusPulse>,
    background_count: Arc<dyn Fn() -> usize + Send + Sync>,
) -> pir_core::agent_session::SessionEventHandler {
    Arc::new(move |event| {
        use pir_core::agent_session::SessionEvent;
        match event {
            SessionEvent::QueueUpdate {
                steering,
                follow_up,
                delivered_steering,
                delivered_follow_up,
            } => {
                let _ = events.send(WorkerEvent::QueueUpdate {
                    steering,
                    follow_up,
                    delivered_steering,
                    delivered_follow_up,
                });
            }
            SessionEvent::ThinkingLevelChanged { level } => {
                let _ = events.send(WorkerEvent::ThinkingLevelChanged(level));
            }
            // Background tool completions (`TOOL-BACKGROUND-SCOPE.md` §2.4.5):
            // the batch that started a `background: true` call answered with a
            // placeholder, so its block stays pending while the turn moves on.
            // The real result arrives here, out of band, and replaces that
            // block in place by call id through the SAME `ToolUpdate` path a
            // foreground result uses.
            SessionEvent::BackgroundToolEnd {
                call_id,
                tool_name,
                parent_call_id,
                is_error,
                duration_ms,
                output,
                images,
                details,
                ..
            } => {
                // Nested completions (`parentToolCallId` set) have no
                // transcript block of their own: their start/end events were
                // skipped above (`parent_call_id.is_some()`), so the block
                // lookup by call id would miss and this handler would append a
                // bogus TOP-LEVEL block for a call the transcript never
                // showed. Only the running-count refresh below applies to
                // them.
                if parent_call_id.is_none() {
                    let _ = events.send(WorkerEvent::BackgroundFinished {
                        tool_name: tool_name.clone(),
                        is_error,
                        duration_ms,
                    });
                    // `tool_execution_end` parity: record the real duration
                    // and flip the block's phase before the output lands.
                    let _ = events.send(WorkerEvent::ToolExecutionFinished {
                        call_id: call_id.clone(),
                        tool_name: tool_name.clone(),
                        is_error,
                        blocked: false,
                        duration_ms,
                    });
                    let _ = events.send(WorkerEvent::ToolUpdate {
                        call_id: Some(call_id),
                        request_id: None,
                        tool_name,
                        // The marker (the only shape a background completion
                        // carries) tells the UI to KEEP the block's streamed
                        // arguments: the completion has no arguments of its
                        // own, and the placeholder block already shows the
                        // real command/input.
                        args: serde_json::json!({ "background": true }),
                        output,
                        is_error,
                        blocked: false,
                        details,
                        // The completion event carries the real result's image
                        // blocks (`SessionEvent::BackgroundToolEnd.images`): a
                        // detached call has no transcript message, so this is
                        // the only delivery surface. Forwarding them keeps a
                        // background `read`/screenshot result rendering exactly
                        // like the foreground path.
                        images,
                        partial: false,
                    });
                }
                // Running-count refresh (`bg: N`): the session registry
                // settled this call BEFORE the event fired, so this snapshot
                // is the post-completion count.
                let _ = events.send(WorkerEvent::BackgroundCalls(background_count()));
                // Out-of-band session event: a plugin may have flipped a
                // status while settling it, so publish before the next safety
                // re-read.
                pulse.signal();
            }
            SessionEvent::CompactionStart { .. } => {
                // Automatic (threshold/overflow) and manual runs both report
                // the session-owned truth. `/compact` no longer sends its own
                // `CompactionStarted`, so this single path owns the OSC
                // transition; the reason is not needed by the UI state
                // machine (the end event carries it for the manual flag).
                let _ = events.send(WorkerEvent::CompactionStarted);
            }
            SessionEvent::CompactionEnd {
                reason,
                aborted,
                error_message,
                ..
            } => {
                let _ = events.send(WorkerEvent::CompactionEnded {
                    aborted,
                    error: error_message,
                    manual: reason == "manual",
                });
            }
            SessionEvent::EntryAppended { entry } => {
                // The wire payload is already materialized for this session
                // (the TUI is a session-event subscriber regardless), so this
                // filter only avoids channel traffic for the per-turn
                // assistant/toolResult appends the live stream already
                // rendered. User messages appended outside a TUI prompt (an
                // extension's `sendUserMessage`) are the one visible gap.
                if entry_appended_user_text(&entry).is_some() {
                    let _ = events.send(WorkerEvent::EntryAppended { entry });
                }
            }
            SessionEvent::SessionInfoChanged { name } => {
                let _ = events.send(WorkerEvent::SessionInfoChanged { name });
            }
            _ => {}
        }
    })
}

/// The text of a `entry_appended` USER message, or `None` for every entry that
/// must not produce a transcript bubble.
///
/// `entry` is the upstream `{id, message}` wire shape. Only `message.role ==
/// "user"` with at least one non-empty text block qualifies: assistant/
/// toolResult messages are already rendered by the live run stream, custom
/// entries ride `WorkerEvent::CustomEntry`, and non-message entries
/// (compaction/session-info/label/model-change/…) have no chat row.
#[doc(hidden)]
pub fn entry_appended_user_text(entry: &serde_json::Value) -> Option<String> {
    let message = entry.get("message")?;
    if message.get("role").and_then(serde_json::Value::as_str) != Some("user") {
        return None;
    }
    // Build the display head only: collecting the whole JSON text first
    // allocated another full-size copy of a pasted prompt just to compare it
    // against the already-capped optimistic bubble (A28-F02).
    collect_user_display_text(
        message
            .get("content")
            .and_then(serde_json::Value::as_array)?
            .iter()
            .filter(|block| block.get("type").and_then(serde_json::Value::as_str) == Some("text"))
            .filter_map(|block| block.get("text").and_then(serde_json::Value::as_str)),
    )
}

/// Whether `raw`/`display` are already represented by the trailing user
/// bubbles of `entries` (the optimistic prompt bubble, or the bubbles a
/// `queue_update` delivery pushed).
///
/// Only a trailing RUN of `ChatEntry::User` rows is scanned: a multi-message
/// delivery pushes its bubbles together, while an assistant/tool/notice row
/// after the last user row means this is a new message and must enter the
/// transcript. Comparing both spellings covers the markdown-transformed
/// display text of a typed prompt and the raw text used by queue delivery and
/// the `entry_appended` wire.
///
/// Both sides are folded to the display form first: the optimistic bubble shows
/// the folded `[image …]` label while the `entry_appended` wire carries the
/// same prompt with the `<file name="…">` marker the worker expanded, so an
/// unfolded compare would never match and the message would render twice.
#[doc(hidden)]
pub fn user_message_already_rendered(entries: &[ChatEntry], raw: &str, display: &str) -> bool {
    let fold = crate::attachment_display::fold_attachment_paths_for_display;
    let (raw, display) = (fold(raw), fold(display));
    for entry in entries.iter().rev() {
        match entry {
            ChatEntry::User(existing) if *existing == raw || *existing == display => return true,
            ChatEntry::User(_) => continue,
            _ => return false,
        }
    }
    false
}

/// Record a display spelling whose optimistic bubble was just painted, so the
/// matching `entry_appended` echo can be recognised by IDENTITY.
///
/// [`user_message_already_rendered`] is a TEXT scan over the trailing run of
/// `ChatEntry::User` rows, and it bails at the first other row. Anything the
/// transcript appends between the optimistic bubble and the echo — a
/// `session_start` handler's `ctx.ui.notify`, a retry countdown line, a
/// compaction notice — therefore makes the scan answer `false` and the typed
/// input renders a second time. This registry is the interleaving-proof half:
/// the submit registers the exact spelling it painted, and the echo spends it.
pub fn note_submitted_echo(
    pending: &std::sync::Mutex<std::collections::VecDeque<String>>,
    display: &str,
) {
    if display.is_empty() {
        return;
    }
    pending
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .push_back(display.to_string());
}

/// Spend the registration for one `entry_appended` echo: `true` (and the
/// record is dropped) when the echo is a prompt whose optimistic bubble this
/// run already painted.
///
/// `spellings` are the candidate forms of the echo — the raw wire text and,
/// when a markdown transformer ran, the capped display spelling — and a record
/// matching any of them is this echo.
///
/// FIFO is the expected order, but scanning the WHOLE queue (rather than only
/// the front) keeps one unreconciled record from stalling every later prompt
/// until the run settles: a dropped echo (an append that failed, a message the
/// host never persisted) would otherwise sit at the front and make each
/// subsequent real echo look like a fresh message — the same duplicate the
/// registry exists to prevent.
///
/// A miss does NOT clear anything: the caller tries the raw spelling before
/// rendering and the display spelling after, and the first attempt may
/// legitimately miss a record that only the transformed spelling matches.
/// [`clear_submitted_echoes`] drops whatever a run never reconciled.
pub fn take_submitted_echo(
    pending: &std::sync::Mutex<std::collections::VecDeque<String>>,
    spellings: &[&str],
) -> bool {
    let mut pending = pending
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let Some(index) = pending
        .iter()
        .position(|record| spellings.contains(&record.as_str()))
    else {
        return false;
    };
    pending.remove(index);
    true
}

/// Drop every unreconciled submit registration. Called when a run settles: all
/// of a run's `entry_appended` echoes are emitted from its preamble, i.e.
/// before `Idle`/`RunSettled`, so anything still registered belongs to a run
/// that never appended its prompt.
pub fn clear_submitted_echoes(pending: &std::sync::Mutex<std::collections::VecDeque<String>>) {
    pending
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .clear();
}

/// The native-status publisher loop, shared by the worker task and tests.
///
/// `read` snapshots the plugin host and `publish` mirrors a CHANGED snapshot
/// into the UI cell. The loop publishes nothing on an unchanged read —
/// including the safety-timeout wake — so an idle TUI repaints only when the
/// snapshot really changes.
pub async fn run_status_publisher<F, G>(
    pulse: Arc<StatusPulse>,
    safety: Duration,
    mut read: F,
    mut publish: G,
) where
    F: FnMut() -> Vec<(String, String)>,
    G: FnMut(Vec<(String, String)>),
{
    let mut cache = NativeStatusCache::new();
    loop {
        let observed = pulse.generation();
        let next = read();
        if cache.apply(&next) {
            publish(next);
        }
        pulse.wait_for_change(observed, safety).await;
    }
}

/// Mirror the session's native plugin status snapshot
/// ([`pir_core::agent_session::AgentSession::plugin_statuses`]) into the UI's
/// shared cell when it changes.
///
/// The publisher is event-driven: worker boundaries that can mutate status
/// signal its [`StatusPulse`], and the slow [`NATIVE_STATUS_SAFETY_INTERVAL`]
/// re-read catches out-of-band changes (the phone client's own stop endpoint,
/// plugin timers). There is no fixed status-polling cadence. The task ends
/// with the worker runtime.
fn spawn_native_status_publisher(
    session: std::sync::Arc<pir_core::agent_session::AgentSession>,
    published: Arc<Mutex<Vec<(String, String)>>>,
    pulse: Arc<StatusPulse>,
) {
    tokio::spawn(run_status_publisher(
        pulse,
        NATIVE_STATUS_SAFETY_INTERVAL,
        move || session.plugin_statuses(),
        move |next| {
            *published
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner) = next;
        },
    ));
}

pub(crate) async fn worker_loop(
    events: WorkerEventSender,
    mut commands: tokio::sync::mpsc::Receiver<WorkerCommand>,
    streaming: Arc<AtomicBool>,
    pulse: Arc<StatusPulse>,
    parts: WorkerParts,
) {
    let WorkerParts {
        configured,
        extensions,
        session_plan,
        session_dir,
        resources,
        tool_selection,
        native_statuses,
        overrides,
    } = parts;
    let Some(configured) = configured else {
        let message = no_model_configured_message(&super::global_agent_dir());
        // F2: the error notice AND the run-end signal — the UI's optimistic
        // `Working` label has no run to end it otherwise (see
        // [`worker_level_failure_signals`]).
        emit_worker_level_failure(&events, message.clone());
        // Drain commands so Ctrl+D still exits — and answer the run-shaped
        // ones, so a prompt submitted from here neither spins nor vanishes.
        drain_unrunnable_commands(&mut commands, &events, message).await;
        return;
    };

    // ONE AgentSession for the whole interactive run (session storage,
    // compaction, steering/abort, extension lifecycle). `session_start` is
    // dispatched once during this startup, before the command loop
    // (PIR-TUI-042: upstream does it during interactive startup,
    // interactive-mode.ts:1102 -> agent-session.ts:3339; see the call below);
    // the `input` transform is dispatched by the facade on the first prompt.
    // The discovered skills/templates back `/skill:<name>` + `/template`
    // prompt-command expansion inside the facade.
    let startup_session_dir = session_dir.resolve(&super::current_cwd_text());
    let session = match build_agent_session(
        configured,
        extensions.as_deref(),
        &session_plan,
        &startup_session_dir,
        &resources,
        tool_selection,
        &overrides,
    ) {
        // `build_agent_session` uses `AgentSession::new_arc`, which already
        // binds the phone builtin's live adapter (a `Weak`, so no cycle) and
        // seeds its first publication.
        Ok(session) => session,
        Err(error) => {
            // F2: same worker-level failure shape as the missing model above —
            // the error notice plus the run-end signal that stops the UI's
            // optimistic `Working` label.
            let message = format!("cannot start the agent session: {error}");
            emit_worker_level_failure(&events, message.clone());
            drain_unrunnable_commands(&mut commands, &events, message).await;
            return;
        }
    };
    // PIR-TUI-013: a `--continue`/opened-at-startup transcript must reach the
    // native plugins before the first prompt. `AgentSession` pushes the
    // session-context snapshot before every prompt and after every run, but
    // the startup attach had no push: `todo` replay and the `memory` session
    // binding observed an empty session until the first prompt. Push once
    // here, after the session exists and before the UI can issue `/todos`.
    session.push_session_context_on_attach().await;
    // Session-scoped auth/refresh handle for the UI (SNAP10 P2-S8-2): `/login`,
    // provider model refresh and Radius token auth upgrade this weak handle
    // and call `AgentSession`'s session-scoped entry points instead of the
    // process-shared static/native path. One session for the whole run.
    let _ = events.send(WorkerEvent::AgentSessionReady(std::sync::Arc::downgrade(
        &session,
    )));
    // Native plugin command snapshot for the slash router AND the slash menu:
    // the session's PluginHost registry is built synchronously with the
    // session, so one send is the whole (static) native command set. The TUI
    // routes `/todos`, `/phone-start`, ... to `DispatchPluginCommand` instead
    // of the model, and feeds the same names+descriptions into autocomplete
    // via `NativeCommandProvider` (dynamic registry data, never a fixed list).
    let native_commands = session
        .native_plugin_command_specs_full()
        .into_iter()
        .map(|spec| SlashCommand {
            name: spec.name,
            description: spec.description,
            argument_hint: spec.argument_hint,
        })
        .collect();
    let _ = events.send(WorkerEvent::NativeCommands(native_commands));
    // The host-normalized shortcut set (native AND JS): keymap contributions
    // with stable ids, the id → backend side map and the host diagnostics.
    // `PluginHost::shortcut_snapshot` reads the registry this session was just
    // built around, so bindings registered during host construction are
    // included; later registrations (a `session_start` handler, `/reload`, a
    // JS definition change) are picked up by the generation watch the UI runs
    // against the live host.
    let shortcut_snapshot = session
        .plugin_host()
        .map(pir_core::plugins::PluginHost::shortcut_snapshot)
        .unwrap_or_default();
    let _ = events.send(WorkerEvent::ShortcutSnapshot(shortcut_snapshot));
    // Native plugin renderer/completion services bound to this session's
    // `PluginHost`; the UI consumes them at the existing renderer/completion
    // seams. `None` when the session has no plugin host or a host whose
    // context is absent (the JS-only path).
    let (native_renderers, native_completions) = session
        .plugin_host()
        .and_then(|host| host.context())
        .map(|context| (context.renderers_arc(), context.completions_arc()))
        .unwrap_or((None, None));
    // The native dialog reply cell rides the same one-shot handoff. Native
    // dialog requests themselves arrive as ordinary presentation
    // notifications, so the TUI needs only this correlation half.
    let native_dialogs = session
        .plugin_host()
        .map(pir_core::plugins::PluginHost::native_dialogs);
    // Raw-terminal-input dispatch needs the host on the UI side: the TUI's
    // input loop must answer consume/pass synchronously, so the hook runs on a
    // dedicated thread (never the worker's agent loop) with a small budget.
    let terminal_plugins = session.plugin_host_arc();
    if native_renderers.is_some()
        || native_completions.is_some()
        || native_dialogs.is_some()
        || terminal_plugins.is_some()
    {
        let _ = events.send(WorkerEvent::PluginServicesReady {
            renderers: native_renderers,
            completions: native_completions,
            dialogs: native_dialogs,
            plugins: terminal_plugins,
        });
    }
    // Native plugin statuses (`AgentPlugin::statuses` → `PluginHost::statuses`)
    // are event-driven, not per rendered frame: one background publisher
    // mirrors the host's current snapshot into the cell the UI merges into its
    // footer. Worker boundaries that can mutate status signal `pulse`; the
    // publisher's slow safety re-read covers changes that happen fully out of
    // band (the phone client's own stop endpoint, a plugin flipping its status
    // from a timer). An unchanged snapshot never reaches the UI cell, so the
    // safety wake cannot repaint an idle footer.
    spawn_native_status_publisher(
        std::sync::Arc::clone(&session),
        std::sync::Arc::clone(&native_statuses),
        std::sync::Arc::clone(&pulse),
    );
    // Hand the `/tree` branch-summarization cancellation latch to the TUI
    // (upstream reaches `session.abortBranchSummary()` directly; pir's TUI
    // only has the event channel, so the shared handle travels once, right
    // after the session exists).
    let _ = events.send(WorkerEvent::BranchSummaryAbortHandle(
        session.branch_summary_abort_handle(),
    ));
    // Retry-notice sink (upstream `auto_retry_start`/`auto_retry_end` session
    // events → `RetryStatusIndicator`): the session's retry wait forwards the
    // countdown lifecycle so the TUI can render and cancel it.
    {
        let events = events.clone();
        session.set_host_retry_notice(std::sync::Arc::new(move |event| match event {
            pir_core::agent_session::RetryEvent::Scheduled(notice) => {
                let _ = events.send(WorkerEvent::RetryScheduled {
                    attempt: notice.attempt,
                    max_attempts: notice.max_attempts,
                    delay_ms: notice.delay_ms,
                });
            }
            pir_core::agent_session::RetryEvent::Settled
            | pir_core::agent_session::RetryEvent::Cancelled(_) => {
                let _ = events.send(WorkerEvent::RetryFinished);
            }
        }));
    }
    // Session-level events (upstream `AgentSessionEvent`, emitted outside the
    // agent-loop `AgentEvent` stream). ONE subscriber covers every TUI-visible
    // kind: the session fans an event out by cloning it per handler, so a
    // single closure keeps the per-event cost at zero clones (and keeps the
    // `queue_update` pending display, the effective thinking level, background
    // completions, automatic compaction, out-of-band user appends and the
    // session name on the same ordered channel). See [`session_event_bridge`].
    let background_count: Arc<dyn Fn() -> usize + Send + Sync> = {
        let session = std::sync::Arc::clone(&session);
        Arc::new(move || session.background_calls().len())
    };
    // RSS-A: the transcript bridge consumes only USER `entry_appended`
    // entries (assistant/toolResult already stream live). Declare that
    // interest so the session producer never clones/serializes the payloads
    // this handler would discard.
    session.on_session_event_with_interest(
        session_event_bridge(
            events.clone(),
            std::sync::Arc::clone(&pulse),
            background_count,
        ),
        pir_core::agent_session::SessionEventInterest::EntryAppendedUserOnly,
    );

    // Live tool-output streaming: route every call-id-carrying partial into
    // the matching tool block (upstream tool_execution_update rendering —
    // the shell tools stream throttled rolling output snapshots while a
    // command runs; the scheduler stamps toolCallId/toolName onto them).
    {
        let events = events.clone();
        session.set_host_tool_update(std::sync::Arc::new(move |partial: serde_json::Value| {
            let call_id = partial
                .get("toolCallId")
                .and_then(serde_json::Value::as_str)
                .map(str::to_owned);
            let tool_name = partial
                .get("toolName")
                .and_then(serde_json::Value::as_str)
                .unwrap_or("tool")
                .to_owned();
            let output = partial
                .get("content")
                .and_then(serde_json::Value::as_array)
                .map(|blocks| {
                    blocks
                        .iter()
                        .filter_map(|block| block.get("text").and_then(serde_json::Value::as_str))
                        .collect::<Vec<_>>()
                        .join("")
                })
                .unwrap_or_default();
            let is_error = partial
                .get("isError")
                .and_then(serde_json::Value::as_bool)
                .unwrap_or(false);
            let args = partial
                .get("args")
                .cloned()
                .unwrap_or(serde_json::Value::Null);
            let images = tool_images_from_json(partial.get("content"));
            // A live partial can carry structured `details` of its own — the
            // subagent builtin emits one `SingleResult` snapshot per child
            // turn (mode/step/pending/usage/transcript), and upstream renders
            // `partialResult.details` exactly like a finalized result while
            // the block stays pending (`isPartial`). Dropping them here left
            // the running block with no per-step entries at all
            // (PIR-TUI-004).
            let details = partial
                .get("details")
                .cloned()
                .filter(|value| !value.is_null());
            let _ = events.send(WorkerEvent::ToolUpdate {
                call_id,
                request_id: None,
                tool_name,
                args,
                output,
                is_error,
                blocked: false,
                details,
                images,
                partial: true,
            });
        }));
    }

    // Resume/attach replay (upstream `rebindCurrentSession` →
    // `renderCurrentSessionState` → `renderInitialMessages`,
    // interactive-mode.ts:2218/4208): a resumed (`-c` / `--session`) or
    // forked (`--fork`) plan starts with its prior conversation visible
    // instead of an empty TUI. Fresh plans replay nothing.
    let first_user = replay_transcript_entries(&session, &events).await;
    announce_paged_session(&session, &events).await;
    // PIR-TUI-042: upstream emits `session_start` during interactive startup,
    // before any prompt (interactive-mode.ts:1102 `rebindCurrentSession` in
    // `init()` -> agent-session.ts:3339 `bindExtensions` emit), so
    // `ctx.ui.setStatus` / `ctx.ui.setWidget` rows a handler sets there are
    // visible in the READY frame. pir's only trigger used to be the first
    // prompt (`prompt_input.rs` / `start_run`), which left those rows
    // invisible until the first turn. Reuse the same once-guarded block: the
    // prompt paths observe the flag and never re-emit (no second
    // `session_start`, no duplicate rows), and the TUI loop's existing
    // per-tick presentation drain paints what the handlers queued.
    //
    // Placement: after the replay (a handler's `sendUserMessage` append must
    // not appear twice: pre-replay it would ride both the live
    // `entry_appended` bridge and the replayed transcript) and after the
    // session-event bridge is installed (a handler's `setThinkingLevel` /
    // rename emits a live session event the footer must see), but before the
    // `announce_session_attached` / `Status` sends below — so the queued
    // notifications are always followed by a worker event that wakes the UI
    // loop for its drain (the rows land in the first settled frame).
    //
    // Interactive-only by construction: the SDK/print/RPC hosts never run
    // this worker, so PIR-SDK-013's first-prompt policy is untouched.
    session.ensure_session_start().await;
    // The initial tab (a no-op with `--no-session`, which has no file).
    announce_session_attached(
        &session,
        &events,
        session.state().session_path.clone(),
        first_user.as_deref(),
    )
    .await;
    match &session.state().session_path {
        Some(path) => {
            let _ = events.send(WorkerEvent::Status(format!("Session: {path}")));
        }
        None => {
            let _ = events.send(WorkerEvent::Status(
                "Session off (--no-session): transcript kept in memory".to_string(),
            ));
        }
    }

    // Commands are serviced between AND during runs: while a prompt is in
    // flight the select loop keeps draining the channel so steering /
    // follow-up input and aborts reach the running agent (upstream
    // `session.steer` during streaming); further prompts queue behind the
    // active run.
    let mut queued_prompts: std::collections::VecDeque<String> = std::collections::VecDeque::new();
    // `/debug` (v1): the session-scoped debug-mode latch. Lives on the worker
    // thread for the whole TUI session; `run_prompt` reads it at each run's
    // settle seam and `handle_session_command` toggles/reports it.
    let debug_mode = DebugMode::default();
    // PIR-TUI-043: upstream starts the turn a `session_start` handler's
    // `pi.sendUserMessage` queued — `bindExtensions` AWAITS the emit
    // (agent-session.ts:3339), the handler's `sendUserMessage` runs `prompt()`
    // (:2429-2467), and an idle `prompt()` runs `_startRun` (:2172 → :1873).
    // pir's startup dispatch only QUEUES the run (`ensure_session_start` →
    // `consume_send_user_message`, notifications.rs:1487-1490), so pump it
    // ONCE here, through the same idle pump every processed command uses,
    // before the loop first blocks in `commands.recv()` (a queued turn with
    // no consumer would otherwise wait for the user's first command).
    // Exactly-once: `take_pending_custom_run` pops the record, so the
    // end-of-command pump can never re-run this one; a NEW idle
    // `sendUserMessage` queued while this turn runs is still consumed there
    // like any other. Interactive-only by construction (`worker_loop` has one
    // caller, the TUI main): SDK/print/RPC hosts never run this pump, so
    // PIR-SDK-013's first-prompt policy is untouched.
    pump_pending_custom_runs(
        RunServices {
            session: &session,
            events: &events,
            streaming: &streaming,
            session_dir: &session_dir,
            debug_mode: &debug_mode,
            pulse: &pulse,
        },
        &mut commands,
        &mut queued_prompts,
    )
    .await;
    loop {
        let command = if queued_prompts.is_empty() {
            // Idle commands can be queued by detached plugin tasks (the
            // foreman approval task sends a trigger-turn custom message after
            // the dialog resolves). A bounded idle wait lets the pump observe
            // those runs without requiring the next user prompt.
            match tokio::time::timeout(std::time::Duration::from_millis(250), commands.recv()).await
            {
                Ok(Some(command)) => command,
                Ok(None) => break,
                Err(_) => {
                    pump_pending_custom_runs(
                        RunServices {
                            session: &session,
                            events: &events,
                            streaming: &streaming,
                            session_dir: &session_dir,
                            debug_mode: &debug_mode,
                            pulse: &pulse,
                        },
                        &mut commands,
                        &mut queued_prompts,
                    )
                    .await;
                    continue;
                }
            }
        } else {
            // F13: prompts queued during the last run still have to run, but
            // the command channel closing (the UI exited) must win — probe it
            // FIRST and exit DISCARDING the queue: draining it would keep
            // burning tokens and appending to the session with no consumer
            // for the events. While the channel is open, an arrived prompt
            // queues behind the earlier ones (FIFO) and other commands are
            // handled before the queue.
            let arrived = commands.try_recv();
            // An arrived prompt queues (push_back above) and waits for the
            // earlier prompts (FIFO). Probing it as `Arrived` would ALSO run
            // it immediately — the same prompt then runs twice (F13
            // duplicate: once as the arrived command, once when the queue
            // pops it). Non-prompt commands still beat the queue.
            let arrived_prompt = matches!(&arrived, Ok(WorkerCommand::Prompt(_)));
            if let Ok(WorkerCommand::Prompt(text)) = &arrived {
                queued_prompts.push_back(text.clone());
            }
            let probe = match &arrived {
                Err(tokio::sync::mpsc::error::TryRecvError::Disconnected) => {
                    WorkerQueueProbe::Disconnected
                }
                Ok(_) if arrived_prompt => WorkerQueueProbe::Empty,
                Ok(_) => WorkerQueueProbe::Arrived,
                Err(_) => WorkerQueueProbe::Empty,
            };
            match worker_queue_step(&mut queued_prompts, probe) {
                WorkerQueueStep::RunQueued(text) => WorkerCommand::Prompt(text),
                WorkerQueueStep::RunArrived => match arrived {
                    Ok(command) => command,
                    Err(_) => continue,
                },
                WorkerQueueStep::Wait => continue,
                WorkerQueueStep::ExitDiscardQueue => break,
            }
        };
        match command {
            WorkerCommand::Prompt(text) => {
                run_prompt(
                    WorkerRun::Prompt(text),
                    RunServices {
                        session: &session,
                        events: &events,
                        streaming: &streaming,
                        session_dir: &session_dir,
                        debug_mode: &debug_mode,
                        pulse: &pulse,
                    },
                    &mut commands,
                    &mut queued_prompts,
                )
                .await;
            }
            other => {
                handle_session_command(other, &session, &events, &session_dir, &debug_mode).await;
            }
        }
        // Central status-pulse boundary: EVERY handled command can change the
        // plugin host's status snapshot (phone start/stop, native plugin
        // commands, model/thinking changes, todo/session events). One signal
        // per command keeps the wake points in one place instead of
        // scattering them across handlers; the publisher re-reads and
        // publishes only when the snapshot actually changed.
        pulse.signal();
        // Idle housekeeping (upstream applies an extension's side effects as
        // its call happens): apply the actionable notifications extensions
        // queued outside a run and start a run for every custom message sent
        // with `triggerTurn` while idle — upstream starts that run
        // immediately instead of waiting for the next prompt. Skipped while
        // prompts wait in the queue (they keep their FIFO order first).
        if !queued_prompts.is_empty() {
            continue;
        }
        pump_pending_custom_runs(
            RunServices {
                session: &session,
                events: &events,
                streaming: &streaming,
                session_dir: &session_dir,
                debug_mode: &debug_mode,
                pulse: &pulse,
            },
            &mut commands,
            &mut queued_prompts,
        )
        .await;
    }
    // The UI exited (command channel closed): tear the session down — every
    // plugin's `on_shutdown` runs exactly once here, releasing the `mcp`
    // builtin's stdio connections and child processes gracefully. Bounded:
    // a stuck `on_shutdown` (network / child process) must not hang the
    // worker thread forever after the user quit.
    let _ = tokio::time::timeout(std::time::Duration::from_secs(2), session.shutdown()).await;
}
