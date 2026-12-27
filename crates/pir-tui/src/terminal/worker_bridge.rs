use super::*;

/// Shared "a worker event was queued" signal plus a native wake handle.
///
/// The bounded `mpsc` channel is not a pollable handle. The flag answers "is
/// anything queued" without touching the channel, and on Windows an idle wait
/// blocks on a semaphore released by [`Self::signal`] instead of polling the
/// flag every millisecond for the whole idle timeout. If the semaphore cannot
/// be created the wait falls back to bounded 50 ms slices (still far cheaper
/// than the old 1 ms tick, and correctness is unchanged: the flag is the
/// source of truth).
#[doc(hidden)]
pub struct WorkerWake {
    flag: std::sync::atomic::AtomicBool,
    #[cfg(windows)]
    semaphore: Option<crossterm_winapi::Semaphore>,
}

impl WorkerWake {
    /// A cleared wake signal (with a native semaphore on Windows when one can
    /// be created).
    #[doc(hidden)]
    pub fn new() -> Self {
        #[cfg(windows)]
        let semaphore = crossterm_winapi::Semaphore::new().ok();
        Self {
            flag: std::sync::atomic::AtomicBool::new(false),
            #[cfg(windows)]
            semaphore,
        }
    }

    /// Mark an event queued and wake a blocked idle wait. The flag is stored
    /// BEFORE the release so a woken waiter always observes it.
    #[doc(hidden)]
    pub fn signal(&self) {
        self.flag.store(true, std::sync::atomic::Ordering::Release);
        #[cfg(windows)]
        if let Some(semaphore) = &self.semaphore {
            // At the semaphore's max count (1) the release is a no-op error;
            // the already-signaled permit covers this wake.
            let _ = semaphore.release();
        }
    }

    /// Clear the flag and consume one stale permit. Called BEFORE the drain
    /// (PIR-TUI-024): an event queued before the clear is drained, one queued
    /// after leaves the flag set and the semaphore signaled.
    #[doc(hidden)]
    pub fn clear(&self) {
        self.flag.store(false, std::sync::atomic::Ordering::Release);
        #[cfg(windows)]
        if let Some(semaphore) = &self.semaphore {
            // A permit left over from a signal the caller already observed by
            // reading the flag would otherwise wake the next idle wait once
            // more. Non-blocking; the flag check is the authority.
            let raw = **semaphore.handle() as isize;
            // SAFETY: `raw` is the semaphore's live HANDLE owned by `self`;
            // a zero timeout only consumes a permit already released.
            #[expect(
                unsafe_code,
                reason = "WaitForSingleObject(0) drains one stale semaphore permit"
            )]
            unsafe {
                windows_sys::Win32::System::Threading::WaitForSingleObject(raw, 0);
            }
        }
    }

    /// The raw "an event was queued" flag (the Unix wait reads it).
    #[cfg(not(windows))]
    #[doc(hidden)]
    pub fn flag(&self) -> &std::sync::atomic::AtomicBool {
        &self.flag
    }

    /// Whether an event has been queued and not yet drained.
    #[doc(hidden)]
    pub fn is_signaled(&self) -> bool {
        self.flag.load(std::sync::atomic::Ordering::Acquire)
    }

    /// Whether an idle wait can block on the native semaphore.
    #[cfg(windows)]
    #[doc(hidden)]
    pub fn has_native_wake(&self) -> bool {
        self.semaphore.is_some()
    }

    /// Block until signaled or `timeout` elapses. The native semaphore makes
    /// this a real blocking wait on Windows; elsewhere it sleeps and reports
    /// the flag (the shipped non-Windows input wait polls the flag directly).
    #[doc(hidden)]
    pub fn wait_for_signal(&self, timeout: std::time::Duration) -> bool {
        #[cfg(windows)]
        {
            use windows_sys::Win32::Foundation::WAIT_OBJECT_0;
            use windows_sys::Win32::System::Threading::WaitForSingleObject;
            let Some(raw) = self.raw_handle() else {
                std::thread::sleep(timeout);
                return self.is_signaled();
            };
            let millis = u32::try_from(timeout.as_millis()).unwrap_or(u32::MAX);
            // SAFETY: `raw` is the semaphore's live HANDLE owned by `self`;
            // the timeout bounds the wait.
            #[expect(unsafe_code, reason = "WaitForSingleObject on the wake semaphore")]
            let result = unsafe { WaitForSingleObject(raw, millis) };
            result == WAIT_OBJECT_0
        }
        #[cfg(not(windows))]
        {
            std::thread::sleep(timeout);
            self.is_signaled()
        }
    }

    /// The semaphore's raw HANDLE (`isize`, windows-sys' HANDLE type).
    #[cfg(windows)]
    pub(crate) fn raw_handle(&self) -> Option<isize> {
        self.semaphore
            .as_ref()
            .map(|semaphore| **semaphore.handle() as isize)
    }
}

impl WorkerEventSender {
    pub(crate) fn new(tx: std::sync::mpsc::SyncSender<WorkerEvent>) -> Self {
        Self {
            tx,
            pending_deltas: Arc::new(Mutex::new(PendingDeltas::default())),
            wake: Arc::new(WorkerWake::new()),
        }
    }

    /// The shared "an event was queued" signal (see the field docs).
    pub(crate) fn wake_flag(&self) -> Arc<WorkerWake> {
        Arc::clone(&self.wake)
    }

    /// Signal the UI's input wait AFTER a successful queue push.
    fn note_queued(&self) {
        self.wake.signal();
    }

    pub(crate) fn send(
        &self,
        event: WorkerEvent,
    ) -> Result<(), Box<std::sync::mpsc::SendError<WorkerEvent>>> {
        match event {
            WorkerEvent::StreamDelta { text } => {
                self.push_delta(DeltaKind::Stream, text);
                Ok(())
            }
            WorkerEvent::ThinkingDelta { text } => {
                self.push_delta(DeltaKind::Thinking, text);
                Ok(())
            }
            event => {
                // Flush buffered live text BEFORE the next non-delta event
                // (notably `AssistantDone`, which replaces the live entry
                // with the authoritative message) so the UI observes the
                // provider's ordering.
                self.flush_deltas();
                let result = self.tx.send(event).map_err(Box::new);
                if result.is_ok() {
                    self.note_queued();
                }
                result
            }
        }
    }

    /// UI-thread fallback: never blocks. The UI thread is the queue's
    /// consumer, so a blocking send there could deadlock once the queue is
    /// full. Used only for notices whose worker thread could not be spawned;
    /// at the bound the notice is dropped instead of freezing the loop.
    pub(crate) fn try_send_notice(&self, event: WorkerEvent) {
        if self.tx.try_send(event).is_ok() {
            self.note_queued();
        }
    }

    /// Append one provider delta and try to hand the whole pending chunk to
    /// the bounded queue. `try_send` keeps the worker responsive; on `Full`
    /// the chunk is put back and the next delta/flush retries it.
    fn push_delta(&self, kind: DeltaKind, text: String) {
        if text.is_empty() {
            return;
        }
        // Hold the lock across the `try_send` so concurrent flushes cannot
        // reorder text that was already accumulated.
        let mut pending = self
            .pending_deltas
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let chunk = match kind {
            DeltaKind::Stream => {
                pending.stream.push_str(&text);
                std::mem::take(&mut pending.stream)
            }
            DeltaKind::Thinking => {
                pending.thinking.push_str(&text);
                std::mem::take(&mut pending.thinking)
            }
        };
        let event = match kind {
            DeltaKind::Stream => WorkerEvent::StreamDelta { text: chunk },
            DeltaKind::Thinking => WorkerEvent::ThinkingDelta { text: chunk },
        };
        match self.tx.try_send(event) {
            Ok(()) => {
                self.note_queued();
            }
            Err(std::sync::mpsc::TrySendError::Full(event)) => {
                // Queue at its bound: put the chunk back for the next
                // delta/flush. The lock is held across `try_send`, so the
                // buffer is still empty and the move preserves order.
                let text = match event {
                    WorkerEvent::StreamDelta { text } | WorkerEvent::ThinkingDelta { text } => text,
                    _ => return,
                };
                match kind {
                    DeltaKind::Stream => pending.stream = text,
                    DeltaKind::Thinking => pending.thinking = text,
                }
            }
            Err(std::sync::mpsc::TrySendError::Disconnected(_)) => {}
        }
    }

    /// Flush buffered delta text through the bounded channel. Called before
    /// every non-delta event; blocks (backpressure) if the queue is full.
    /// Holding the delta lock while blocked is safe: only producers take it,
    /// and the UI never does.
    fn flush_deltas(&self) {
        let mut pending = self
            .pending_deltas
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if !pending.stream.is_empty() {
            let text = std::mem::take(&mut pending.stream);
            if self.tx.send(WorkerEvent::StreamDelta { text }).is_ok() {
                self.note_queued();
            }
        }
        if !pending.thinking.is_empty() {
            let text = std::mem::take(&mut pending.thinking);
            if self.tx.send(WorkerEvent::ThinkingDelta { text }).is_ok() {
                self.note_queued();
            }
        }
    }
}

impl ReloadGuard {
    /// Start a reload; `false` when one is already in flight.
    pub fn begin(&mut self) -> bool {
        if self.active {
            return false;
        }
        self.active = true;
        true
    }

    /// The off-thread discovery finished (applied on the UI thread).
    pub fn finish(&mut self) {
        self.active = false;
    }

    pub fn is_active(&self) -> bool {
        self.active
    }
}

impl ReloadOutcome {
    pub(crate) fn failed(error: impl Into<String>) -> Self {
        Self {
            keybindings: Err("reload aborted".to_string()),
            theme_errors: Vec::new(),
            theme_dir_error: None,
            resources: pir_core::coding_agent::resources::DiscoveredResources::default(),
            error: Some(error.into()),
        }
    }
}

/// The blocking half of `/reload`, safe to run on a helper thread: settings
/// load, keybinding parse, custom-theme registration, and the filesystem walk
/// for skills/prompt templates. Theme registration is behind the registry's
/// mutex; nothing else touches UI state.
pub(crate) fn discover_reload_inputs(
    cwd: std::path::PathBuf,
    global_dir: std::path::PathBuf,
    resource_paths: pir_core::coding_agent::resources::ResourcePathOptions,
) -> ReloadOutcome {
    let trusted = pir_core::config::trust::resolve_cwd_trust(&cwd, &global_dir);
    let manager = pir_core::config::settings::SettingsManager::load(
        &global_dir,
        &cwd.join(".pi"),
        &cwd,
        trusted,
    );
    // `/reload` re-reads BOTH keybinding sources: the file may have been
    // edited while the TUI ran (upstream `KeybindingsManager.reload`).
    let loaded_keybindings = pir_core::config::keybindings::load_keybindings_file(&global_dir);
    let keybindings = Keybindings::from_settings_and_file(
        manager.settings.keybindings.as_ref(),
        Some(&loaded_keybindings),
    )
    .map_err(|error| error.to_string());
    let (theme_errors, theme_dir_error) =
        match crate::theme::load_custom_themes(&global_dir.join("themes")) {
            Ok(loaded) => (loaded.errors, None),
            Err(error) => (Vec::new(), Some(error.to_string())),
        };
    let resources = pir_core::coding_agent::resources::DiscoveredResources::discover(
        &pir_core::coding_agent::resources::ResourceDiscoveryOptions {
            cwd: &cwd,
            agent_dir: &global_dir,
            project_trusted: trusted,
            cli_skill_paths: &resource_paths.skill_paths,
            cli_prompt_paths: &resource_paths.prompt_paths,
            no_skills: resource_paths.no_skills,
            no_prompt_templates: resource_paths.no_prompt_templates,
        },
    );
    ReloadOutcome {
        keybindings,
        theme_errors,
        theme_dir_error,
        resources,
        error: None,
    }
}

/// Apply an off-thread [`ReloadOutcome`] on the UI thread: swap keybindings,
/// report theme/resource diagnostics, hot-swap resources into the running
/// session, reload the extension runtime, and replace the reload label with the
/// upstream completion status. Status keys are cleared only after discovery
/// succeeded (a failed reload keeps the previous session's footer keys).
pub(crate) fn apply_reload_outcome(
    app: &mut App,
    entries: &mut Vec<ChatEntry>,
    worker: &WorkerHandle,
    outcome: ReloadOutcome,
) {
    // Every outcome (including the discovery panic) ends the reload: the
    // latch gates prompt/slash/Esc/second-reload until here.
    app.reload.finish();
    let mut working = app
        .working_message
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    if working
        .as_deref()
        .is_some_and(|message| message.starts_with("Reloading"))
    {
        *working = None;
    }
    drop(working);
    if let Some(error) = outcome.error {
        entries.push(ChatEntry::Notice {
            kind: crate::app::NoticeKind::Error,
            text: format!("Reload failed: {error}"),
        });
        return;
    }
    match outcome.keybindings {
        Ok(keybindings) => {
            app.keybindings = keybindings;
            *app.dequeue_hint
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner) =
                app.keybindings.hint_key_text("app.message.dequeue");
            // The extension render contexts read the HOST's resolved key text
            // (upstream #11630): re-push after a keybinding swap, and drop the
            // cached renderer output so already-drawn tool blocks rebuild their
            // hint text on the next frame.
            if let Some(extensions) = app.ext.as_ref() {
                extensions.update_keybinding_hints(app.keybindings.keybinding_hints_json());
            }
            *app.raw_render_epoch
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner) = None;
        }
        Err(error) => entries.push(ChatEntry::Notice {
            kind: crate::app::NoticeKind::Warning,
            text: format!(
                "invalid keybindings in settings.json ({error}); keeping the current bindings"
            ),
        }),
    }
    for (file, error) in &outcome.theme_errors {
        entries.push(ChatEntry::Notice {
            kind: crate::app::NoticeKind::Warning,
            text: format!("skipping theme {file}: {error}"),
        });
    }
    if let Some(error) = &outcome.theme_dir_error {
        entries.push(ChatEntry::Notice {
            kind: crate::app::NoticeKind::Warning,
            text: format!("cannot read themes directory: {error}"),
        });
    }
    super::push_resource_diagnostic_notices(entries, &outcome.resources.diagnostics);
    register_resource_commands(&app.configured, &outcome.resources);
    worker.reload_resources(std::sync::Arc::new(outcome.resources));
    if app.ext_dispatcher.is_some() {
        app.extension_statuses
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clear();
        app.refresh_footer_caches();
    }
    // Skill/prompt-template commands were just replaced: re-query an open
    // popup so a removed skill disappears and a new one is offered without
    // another keystroke. (Extension commands refresh again when the worker's
    // unified reload reports `WorkerEvent::ExtensionsReloaded`.)
    update_autocomplete(app);
    entries.push(ChatEntry::Notice {
        kind: crate::app::NoticeKind::Status,
        text: "Reloaded keybindings, extensions, skills, prompts, themes, and context files."
            .to_string(),
    });
}

// The `ToolUpdate` variant is deliberately unboxed to keep event handling
// straightforward; the size imbalance is harmless on this internal channel.

impl DebugMode {
    fn enabled(&self) -> bool {
        self.enabled.load(Ordering::SeqCst)
    }

    pub(crate) fn set(&self, enabled: bool) {
        self.enabled.store(enabled, Ordering::SeqCst);
    }

    /// The `/debug` status line (the mode state plus its off switch).
    pub(crate) fn status_line(&self) -> String {
        if self.enabled() {
            "Debug mode: on (session only; /debug disable stops it)".to_owned()
        } else {
            "Debug mode: off (session only; /debug enable appends run timings)".to_owned()
        }
    }

    /// Claim `summary` for the auto-report: `true` when it is new (and it is
    /// then recorded as reported), `false` when it was already appended and
    /// the run recorded no new turn.
    fn claim_for_report(&self, summary: &pir_core::diagnostics::RunDiagnostics) -> bool {
        let mut reported = self
            .reported
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if reported.as_ref() == Some(summary) {
            return false;
        }
        *reported = Some(summary.clone());
        true
    }
}

/// Append the last run's timing block as ONE transcript notice when `/debug
/// enable` is on (`/debug disable` sends nothing).
///
/// Called at the run's settle seam in [`run_prompt`] — the run has finished,
/// its summary was stored by the session before the prompt future resolved,
/// and no polling or extra channel is involved. The equality claim keeps it
/// to one block per run: a run that recorded no turn leaves the previous
/// summary in `last_run_diagnostics()`, and that block must not repeat.
pub(crate) fn report_run_diagnostics(
    events: &WorkerEventSender,
    debug_mode: &DebugMode,
    session: &pir_core::agent_session::AgentSession,
) {
    if !debug_mode.enabled() {
        return;
    }
    let Some(summary) = session.last_run_diagnostics() else {
        return;
    };
    if !debug_mode.claim_for_report(&summary) {
        return;
    }
    let _ = events.send(WorkerEvent::Status(crate::slash::run_diagnostics_text(
        &summary,
    )));
}

/// Whether losing this command is acceptable for the user.
///
/// M3: a full queue used to refuse the newest command REGARDLESS of kind, so a
/// stalled worker silently ate the user's prompt, steering text, follow-up, an
/// abort, or a `!` shell command — the one class of message the harness must
/// never drop. Those ride [`WorkerCommandSender::send`], which WAITS for room.
/// Everything else (control/refresh one-shots a later identical command
/// supersedes) keeps the non-blocking path so the UI can still never park
/// indefinitely in the common case.
/// M3 probe: whether a command of this KIND may be dropped when the worker
/// queue is full. Public under `#[doc(hidden)]` so the TUI regression can pin
/// the classification without reaching the private enum (the payloads are
/// irrelevant to the decision).
#[doc(hidden)]
pub fn worker_command_kind_may_be_dropped(kind: &str) -> Option<bool> {
    let command = match kind {
        "prompt" => WorkerCommand::Prompt(String::new()),
        "steer" => WorkerCommand::Steer(String::new()),
        "follow_up" => WorkerCommand::FollowUp(String::new()),
        "bash" => WorkerCommand::Bash {
            command_line: String::new(),
            request_id: 0,
        },
        "abort" => WorkerCommand::Abort,
        "abort_bash" => WorkerCommand::AbortBash,
        "abort_retry" => WorkerCommand::AbortRetry,
        // A paged read the UI has already marked in flight: losing it wedges
        // the scroll-up trigger / search walk, so it rides the must-send path.
        "load_older" => WorkerCommand::LoadOlder { cursor: 0 },
        // A representative coalescing control command.
        "tree_list" => WorkerCommand::TreeList,
        "session_info" => WorkerCommand::SessionInfo,
        _ => return None,
    };
    Some(command_may_be_refused(&command))
}

fn command_may_be_refused(command: &WorkerCommand) -> bool {
    !matches!(
        command,
        WorkerCommand::Prompt(_)
            | WorkerCommand::Steer(_)
            | WorkerCommand::FollowUp(_)
            | WorkerCommand::Bash { .. }
            | WorkerCommand::Abort
            | WorkerCommand::AbortRetry
            | WorkerCommand::AbortBash
            // The load-more latch is set before the send: a refused read is a
            // permanent "loading" spinner, not a lost refresh.
            | WorkerCommand::LoadOlder { .. }
    )
}

impl WorkerCommandSender {
    pub(crate) fn new(sender: tokio::sync::mpsc::Sender<WorkerCommand>) -> Self {
        Self {
            sender,
            refused: Arc::new(AtomicU64::new(0)),
        }
    }

    /// Non-blocking send for a command whose loss is acceptable (a newer one
    /// supersedes it). Control/refresh messages only — user text and aborts go
    /// through [`Self::send`].
    fn try_send(
        &self,
        command: WorkerCommand,
    ) -> Result<(), tokio::sync::mpsc::error::TrySendError<WorkerCommand>> {
        debug_assert!(
            command_may_be_refused(&command),
            "user input must not take the droppable path"
        );
        let result = self.sender.try_send(command);
        if result.is_err() {
            let refused = self.refused.fetch_add(1, Ordering::Relaxed) + 1;
            if refused == 1 || refused.is_multiple_of(WORKER_COMMAND_REPORT_EVERY) {
                pir_core::ext_diag!(
                    "[tui] worker command queue full (capacity \
                     {WORKER_COMMAND_QUEUE_BOUND}); refused the newest control command \
                     ({refused} total)"
                );
            }
        }
        result
    }

    /// Send a command that must not be lost (M3).
    ///
    /// `reserve` grabs ONE slot without blocking when there is room; it only
    /// fails when the receiver is gone (worker exited). When the queue is full
    /// it WAITS for the worker to take one command rather than dropping the
    /// user's text or abort. A wedged worker therefore freezes the UI, which is
    /// a VISIBLE failure; a swallowed prompt or Ctrl+C is a silent one.
    ///
    /// The wait is a `try_send` poll, NOT `blocking_send`: the TUI loop runs
    /// inside `Runtime::block_on` (`src/main.rs` drives `run()` on the
    /// multi-thread runtime), where Tokio is already in a runtime context and
    /// `blocking_send` (which calls its own `block_on`) PANICS with "Cannot
    /// block the current thread from within a runtime" instead of waiting. The
    /// poll needs no runtime context, so it behaves identically on the UI
    /// thread, a worker thread, or a plain thread.
    pub(crate) fn send(
        &self,
        command: WorkerCommand,
    ) -> Result<(), tokio::sync::mpsc::error::SendError<WorkerCommand>> {
        // `try_reserve`'s error payload is `()` (it reserves capacity, not a
        // message), so the classification is by variant.
        match self.sender.try_reserve() {
            Ok(permit) => {
                permit.send(command);
                Ok(())
            }
            Err(tokio::sync::mpsc::error::TrySendError::Closed(())) => {
                Err(tokio::sync::mpsc::error::SendError(command))
            }
            Err(tokio::sync::mpsc::error::TrySendError::Full(())) => {
                // Full: wait for room. The worker owns the single receiver, so
                // this unblocks as soon as it services one command; a dead
                // worker drops the receiver and is reported as `Closed`.
                let mut command = command;
                loop {
                    match self.sender.try_send(command) {
                        Ok(()) => return Ok(()),
                        Err(tokio::sync::mpsc::error::TrySendError::Closed(command)) => {
                            return Err(tokio::sync::mpsc::error::SendError(command));
                        }
                        Err(tokio::sync::mpsc::error::TrySendError::Full(returned)) => {
                            command = returned;
                            std::thread::sleep(WORKER_COMMAND_WAIT_STEP);
                        }
                    }
                }
            }
        }
    }
}

impl CompactionLatch {
    pub fn is_compacting(&self) -> bool {
        self.compacting.load(Ordering::SeqCst)
    }

    pub fn set(&self, value: bool) {
        self.compacting.store(value, Ordering::SeqCst);
    }
}

impl WorkerHandle {
    pub(crate) fn spawn(events: WorkerEventSender, parts: WorkerParts) -> Self {
        let (submit_tx, submit_rx) =
            tokio::sync::mpsc::channel::<WorkerCommand>(WORKER_COMMAND_QUEUE_BOUND);
        let streaming = Arc::new(AtomicBool::new(false));
        let compacting = CompactionLatch::default();
        // Event-driven wake for the native status publisher (shared with the
        // worker loop, its command boundaries, and the run event handler).
        let pulse = StatusPulse::new();
        // Worker-completion signal (see [`WorkerHandle::begin_shutdown`] /
        // [`WorkerHandle::wait_done`]):
        // the thread drops `done_tx` after `worker_loop` returned, i.e. after
        // its bounded `session.shutdown()` had its chance to run.
        let (done_tx, done_rx) = std::sync::mpsc::channel::<()>();
        let spawned = std::thread::Builder::new()
            .name("pir-tui-worker".to_owned())
            // The TUI worker runs the whole agent loop (provider request
            // serialization, MCP result handling, session persistence), not
            // just command dispatch. The platform default (2 MiB on Windows)
            // is not enough for a debug build's frame depth on tool results;
            // 12 MiB matches the main thread's budget policy without paying
            // 64 MiB per TUI run.
            .stack_size(WORKER_THREAD_STACK_BYTES)
            // The outer `events` stays available for the failed-spawn path.
            .spawn({
                let events = events.clone();
                let streaming = Arc::clone(&streaming);
                let pulse = Arc::clone(&pulse);
                move || {
                    let runtime = match tokio::runtime::Builder::new_current_thread()
                        .max_blocking_threads(pir_core::env_daemon::tokio_max_blocking_threads())
                        .enable_all()
                        .build()
                    {
                        Ok(runtime) => runtime,
                        Err(error) => {
                            let _ = events.send(WorkerEvent::Error(error.to_string()));
                            return;
                        }
                    };
                    runtime.block_on(async move {
                        worker_loop(events, submit_rx, streaming, pulse, parts).await;
                    });
                    // Report completion AFTER the loop's bounded teardown
                    // (also on the runtime-build-error early return above,
                    // via the capture's drop).
                    drop(done_tx);
                }
            });
        match spawned {
            Ok(_join_handle) => Self {
                submit_tx: Some(WorkerCommandSender::new(submit_tx)),
                streaming,
                compacting,
                done_rx: Some(done_rx),
            },
            Err(error) => {
                // P2-11: a failed spawn must not panic inside raw mode; the
                // UI keeps running headless with the failure surfaced.
                let _ = events.send(WorkerEvent::Error(format!(
                    "failed to spawn the agent worker thread: {error}"
                )));
                Self {
                    submit_tx: None,
                    streaming,
                    compacting,
                    done_rx: None,
                }
            }
        }
    }

    /// Whether the worker thread is alive (false = degraded headless UI).
    pub(crate) fn is_active(&self) -> bool {
        self.submit_tx.is_some()
    }

    /// Quit path, step 1: close the command channel — the worker's loop then
    /// aborts any in-flight prompt task and runs its bounded
    /// `session.shutdown()` **while the terminal teardown proceeds in
    /// parallel** (see [`WorkerHandle::wait_done`]).
    pub(crate) fn begin_shutdown(&mut self) {
        self.submit_tx = None;
    }

    /// Quit path, step 2: wait — bounded — for the worker thread to finish
    /// its teardown, so a normal Ctrl+D exit actually gets the plugin
    /// `on_shutdown` / mcp teardown done before the process exits. The
    /// caller passes the REMAINING budget of the shared 3s bound (terminal
    /// cleanup already consumed part of it, so `tui.workerShutdown` measures
    /// only the wait left). Worst case (a stuck worker) the wait is
    /// abandoned after the bound; the detached thread then dies with the
    /// process, i.e. the old behavior.
    pub(crate) fn wait_done(&mut self, remaining: std::time::Duration) {
        if let Some(done) = self.done_rx.take() {
            let _ = done.recv_timeout(remaining);
        }
    }

    /// Whether an agent run is in flight (decides steer vs submit and the
    /// Esc interrupt target).
    pub(crate) fn is_streaming(&self) -> bool {
        self.streaming.load(Ordering::SeqCst)
    }

    /// Whether a compaction currently owns the session (manual `/compact` or
    /// an automatic run reported by the session events). A prompt submitted
    /// then must wait for the compaction claim to release.
    pub(crate) fn is_compacting(&self) -> bool {
        self.compacting.is_compacting()
    }

    pub(crate) fn set_compacting(&self, value: bool) {
        self.compacting.set(value);
    }

    pub(crate) fn submit(&self, text: String) {
        if let Some(tx) = &self.submit_tx {
            let _ = tx.send(WorkerCommand::Prompt(text));
        }
    }

    pub(crate) fn steer(&self, text: String) {
        if let Some(tx) = &self.submit_tx {
            let _ = tx.send(WorkerCommand::Steer(text));
        }
    }

    pub(crate) fn follow_up(&self, text: String) {
        if let Some(tx) = &self.submit_tx {
            let _ = tx.send(WorkerCommand::FollowUp(text));
        }
    }

    pub(crate) fn set_model(&self, provider: String, model_id: String, persist: bool) {
        if let Some(tx) = &self.submit_tx {
            let _ = tx.try_send(WorkerCommand::SetModel {
                provider,
                model_id,
                persist,
            });
        }
    }

    pub(crate) fn set_thinking(&self, level: String, persist: bool) {
        if let Some(tx) = &self.submit_tx {
            let _ = tx.try_send(WorkerCommand::SetThinking { level, persist });
        }
    }

    pub(crate) fn abort_bash(&self) {
        if let Some(tx) = &self.submit_tx {
            let _ = tx.send(WorkerCommand::AbortBash);
        }
    }

    pub(crate) fn tree_list(&self) {
        if let Some(tx) = &self.submit_tx {
            let _ = tx.try_send(WorkerCommand::TreeList);
        }
    }

    pub(crate) fn navigate_tree(&self, entry_id: String, switch_epoch: u64) -> bool {
        if let Some(tx) = &self.submit_tx {
            return tx
                .send(WorkerCommand::NavigateTree {
                    entry_id,
                    switch_epoch,
                })
                .is_ok();
        }
        false
    }

    pub(crate) fn debug_info(&self, request: crate::slash::DebugArgument) {
        if let Some(tx) = &self.submit_tx {
            let _ = tx.try_send(WorkerCommand::DebugInfo(request));
        }
    }

    pub(crate) fn run_bash(&self, command: String, request_id: u64) {
        if let Some(tx) = &self.submit_tx {
            let _ = tx.send(WorkerCommand::Bash {
                command_line: command,
                request_id,
            });
        }
    }

    pub(crate) fn abort(&self) {
        if let Some(tx) = &self.submit_tx {
            let _ = tx.send(WorkerCommand::Abort);
        }
    }

    pub(crate) fn abort_retry(&self) {
        if let Some(tx) = &self.submit_tx {
            let _ = tx.send(WorkerCommand::AbortRetry);
        }
    }

    pub(crate) fn compact(&self, instructions: Option<String>) {
        if let Some(tx) = &self.submit_tx {
            let _ = tx.try_send(WorkerCommand::Compact(instructions));
        }
    }

    pub(crate) fn export(&self, output: Option<String>) {
        if let Some(tx) = &self.submit_tx {
            let _ = tx.try_send(WorkerCommand::Export(output));
        }
    }

    pub(crate) fn new_session(&self, switch_epoch: u64) -> bool {
        if let Some(tx) = &self.submit_tx {
            return tx
                .try_send(WorkerCommand::NewSession { switch_epoch })
                .is_ok();
        }
        false
    }

    pub(crate) fn fork_session(&self, label: &'static str, switch_epoch: u64) -> bool {
        if let Some(tx) = &self.submit_tx {
            return tx
                .send(WorkerCommand::ForkSession {
                    label,
                    switch_epoch,
                })
                .is_ok();
        }
        false
    }

    pub(crate) fn set_session_name(&self, name: String) {
        if let Some(tx) = &self.submit_tx {
            let _ = tx.try_send(WorkerCommand::SetSessionName(name));
        }
    }

    pub(crate) fn session_info(&self) {
        if let Some(tx) = &self.submit_tx {
            let _ = tx.try_send(WorkerCommand::SessionInfo);
        }
    }

    pub(crate) fn open_session(
        &self,
        session: pir_core::session_manager::SessionManager,
        switch_epoch: u64,
    ) -> bool {
        if let Some(tx) = &self.submit_tx {
            return tx
                .send(WorkerCommand::OpenSession {
                    session: Box::new(session),
                    switch_epoch,
                })
                .is_ok();
        }
        false
    }

    /// `/sessions` tab switch: hand the target session FILE to the worker,
    /// which opens/parses it there and attaches it (see
    /// [`WorkerCommand::OpenSessionPath`]). The UI never parses the file.
    pub(crate) fn open_session_path(
        &self,
        path: String,
        cwd_override: Option<String>,
        warn_abort: bool,
        switch_epoch: u64,
    ) -> bool {
        if let Some(tx) = &self.submit_tx {
            return tx
                .send(WorkerCommand::OpenSessionPath {
                    path,
                    cwd_override,
                    warn_abort,
                    switch_epoch,
                })
                .is_ok();
        }
        false
    }

    pub(crate) fn share(&self) {
        if let Some(tx) = &self.submit_tx {
            let _ = tx.try_send(WorkerCommand::Share);
        }
    }

    pub(crate) fn import_session(&self, path: String, switch_epoch: u64) -> bool {
        if let Some(tx) = &self.submit_tx {
            return tx
                .send(WorkerCommand::Import { path, switch_epoch })
                .is_ok();
        }
        false
    }

    pub(crate) fn set_scoped_models(&self, refs: Vec<String>) {
        if let Some(tx) = &self.submit_tx {
            let _ = tx.try_send(WorkerCommand::SetScopedModels { refs });
        }
    }

    pub(crate) fn user_message_list(&self) {
        if let Some(tx) = &self.submit_tx {
            let _ = tx.try_send(WorkerCommand::UserMessageList);
        }
    }

    /// Paged load-more: ask the worker for the next older chunk of the
    /// session file (see [`WorkerCommand::LoadOlder`]).
    ///
    /// MUST NOT be dropped. The caller has already set `pages.loading`, and
    /// the load-more trigger/walk treats that flag as "a reply is on the
    /// wire": a refused command would leave it true forever (the scroll-up
    /// path never retries, and the search walk keeps `is_walking()` true,
    /// holding the active poll cadence). `send` only fails when the worker is
    /// gone, which the caller turns into a terminal state.
    pub(crate) fn load_older(&self, cursor: u64) -> bool {
        match &self.submit_tx {
            Some(tx) => tx.send(WorkerCommand::LoadOlder { cursor }).is_ok(),
            None => false,
        }
    }

    /// Paged load-more prefetch: parse the page at `cursor` in the background
    /// and cache it (see [`WorkerCommand::PrefetchOlder`]).
    pub(crate) fn prefetch_older(&self, cursor: u64) {
        if let Some(tx) = &self.submit_tx {
            let _ = tx.try_send(WorkerCommand::PrefetchOlder { cursor });
        }
    }

    pub(crate) fn fork_from_entry(&self, entry_id: String, switch_epoch: u64) -> bool {
        if let Some(tx) = &self.submit_tx {
            return tx
                .send(WorkerCommand::ForkFromEntry {
                    entry_id,
                    switch_epoch,
                })
                .is_ok();
        }
        false
    }

    pub(crate) fn set_auto_compaction(&self, enabled: bool) {
        if let Some(tx) = &self.submit_tx {
            let _ = tx.try_send(WorkerCommand::SetAutoCompact { enabled });
        }
    }

    pub(crate) fn set_steering_mode(&self, all: bool) {
        if let Some(tx) = &self.submit_tx {
            let _ = tx.try_send(WorkerCommand::SetSteeringMode { all });
        }
    }

    pub(crate) fn set_follow_up_mode(&self, all: bool) {
        if let Some(tx) = &self.submit_tx {
            let _ = tx.try_send(WorkerCommand::SetFollowUpMode { all });
        }
    }

    pub(crate) fn set_label(&self, target_id: String, label: Option<String>) {
        if let Some(tx) = &self.submit_tx {
            let _ = tx.try_send(WorkerCommand::SetLabel { target_id, label });
        }
    }

    pub(crate) fn dequeue(&self) {
        if let Some(tx) = &self.submit_tx {
            let _ = tx.try_send(WorkerCommand::Dequeue);
        }
    }

    pub(crate) fn cycle_thinking(&self) {
        if let Some(tx) = &self.submit_tx {
            let _ = tx.try_send(WorkerCommand::CycleThinking);
        }
    }

    pub(crate) fn cycle_model(&self, forward: bool) {
        if let Some(tx) = &self.submit_tx {
            let _ = tx.try_send(WorkerCommand::CycleModel { forward });
        }
    }

    pub(crate) fn set_default_model(&self, provider: String, model_id: String) {
        if let Some(tx) = &self.submit_tx {
            let _ = tx.try_send(WorkerCommand::SetDefaultModel { provider, model_id });
        }
    }

    pub(crate) fn set_default_thinking(&self, level: String) {
        if let Some(tx) = &self.submit_tx {
            let _ = tx.try_send(WorkerCommand::SetDefaultThinking { level });
        }
    }

    fn reload_resources(
        &self,
        resources: std::sync::Arc<pir_core::coding_agent::resources::DiscoveredResources>,
    ) {
        if let Some(tx) = &self.submit_tx {
            let _ = tx.try_send(WorkerCommand::ReloadResources { resources });
        }
    }

    pub(crate) fn navigate_tree_with_summary(
        &self,
        entry_id: &str,
        summarize: bool,
        custom_instructions: Option<String>,
        switch_epoch: u64,
    ) -> bool {
        if let Some(tx) = &self.submit_tx {
            return tx
                .send(WorkerCommand::NavigateTreeWithSummary {
                    entry_id: entry_id.to_string(),
                    summarize,
                    custom_instructions,
                    switch_epoch,
                })
                .is_ok();
        }
        false
    }

    pub(crate) fn upload_bug_report(&self, hint: Option<String>, include_session: bool) {
        if let Some(tx) = &self.submit_tx {
            let _ = tx.try_send(WorkerCommand::BugReportUpload {
                hint,
                include_session,
            });
        }
    }

    /// Send a native plugin slash command to the worker. `false` when the
    /// worker thread is gone (the caller surfaces the degraded-UI notice).
    pub(crate) fn dispatch_plugin_command(&self, name: String, args: String) -> bool {
        match &self.submit_tx {
            Some(tx) => tx
                .send(WorkerCommand::DispatchPluginCommand { name, args })
                .is_ok(),
            None => false,
        }
    }

    /// Send a Rust-backed plugin shortcut to the worker. `false` when the
    /// worker thread is gone.
    pub(crate) fn invoke_plugin_shortcut(&self, key: String) -> bool {
        match &self.submit_tx {
            Some(tx) => tx
                .try_send(WorkerCommand::InvokePluginShortcut { key })
                .is_ok(),
            None => false,
        }
    }
}
