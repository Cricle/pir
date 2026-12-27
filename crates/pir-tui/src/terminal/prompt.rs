use super::*;

/// Submit one NON-command user text as a prompt: the transcript entry shows
/// the markdown-transformed text, the MODEL receives the raw text (P1-2;
/// upstream applies markdown transformers only in display components,
/// `user-message.ts`), and the transform failure surfaces as a transcript
/// notice instead of stderr (P2-10, raw mode). Shared by the plain submit
/// path and the slash fall-through ([`SlashCommandOutcome::SubmitAsPrompt`]) so
/// `/skill:<name>` and template text are submitted exactly like any other
/// prompt.
pub(crate) fn submit_user_prompt(
    app: &mut App,
    entries: &mut Vec<ChatEntry>,
    worker: &WorkerHandle,
    text: &str,
    follow_up: bool,
) {
    // Transform only the display head: the entry is capped anyway, and a
    // markdown pass over a 50 MB paste copied the whole payload for output the
    // transcript would truncate (A28-F02). The model path below still takes
    // the exact raw text.
    let display_src = collect_user_display_text(std::iter::once(text)).unwrap_or_default();
    let (transformed, error) = transform_markdown(app, &display_src, "user", false, None, None);
    if let Some(error) = error {
        entries.push(ChatEntry::Notice {
            kind: crate::app::NoticeKind::Warning,
            text: error,
        });
    }
    let texts = submit_user_texts(text, &transformed);
    let submitted = texts.display.clone();
    let images = image_attachments_of(text);
    submit_prompt(
        app,
        entries,
        worker,
        texts.to_model,
        texts.display,
        follow_up,
    );
    // The user's own images were never rendered: `ChatEntry::User` holds text
    // only, so an attached screenshot showed up as its label and nothing else.
    // Append the same trusted preview rows a tool result uses, right after the
    // bubble this submit just pushed.
    if !images.is_empty()
        && entries
            .iter()
            .rev()
            .any(|entry| matches!(entry, ChatEntry::User(existing) if *existing == submitted))
    {
        entries.push(ChatEntry::Raw {
            call_id: None,
            lines: crate::messages::tool_image_lines(&images, 60),
            render: None,
        });
    }
}

/// The image attachments named by a prompt's `@"…"` references.
///
/// Reads each referenced temp file and base64-encodes it for the preview rows;
/// a path that vanished between paste and submit is skipped (the worker still
/// reports the missing attachment as a hard error, which is where the user
/// finds out). Bounded by the same file cap the preview uses, so a stray
/// multi-gigabyte path cannot spike memory here.
fn image_attachments_of(text: &str) -> Vec<pir_core::ai::types::ImageContent> {
    use base64::Engine as _;
    let mut images = Vec::new();
    for path in crate::clipboard_image::image_references(text) {
        if !crate::attachment_display::has_image_extension(&path) {
            continue;
        }
        let Ok(bytes) =
            crate::image_preview::read_image_file_for_attachment(std::path::Path::new(&path))
        else {
            continue;
        };
        let mime_type = pir_core::coding_agent::tools::image::detect_supported_image_mime_type(
            &bytes[..bytes.len().min(64)],
        )
        .unwrap_or("image/png");
        images.push(pir_core::ai::types::ImageContent {
            data: base64::engine::general_purpose::STANDARD.encode(&bytes),
            mime_type: mime_type.to_owned(),
        });
    }
    images
}

#[doc(hidden)]
pub fn prompt_route(streaming: bool, compacting: bool, follow_up: bool) -> PromptRoute {
    if streaming {
        if follow_up {
            PromptRoute::FollowUp
        } else {
            PromptRoute::Steer
        }
    } else if compacting {
        PromptRoute::QueueDuringCompaction
    } else {
        PromptRoute::Submit
    }
}

/// The transcript rows one prompt queued behind a compaction appends: the
/// Status notice (the input was accepted, not dropped) and the optimistic
/// user bubble. The notice comes FIRST so the trailing user row still wins
/// the `entry_appended` dedupe when the run finally starts.
#[doc(hidden)]
pub fn compaction_queued_entries(display: String) -> [ChatEntry; 2] {
    [
        ChatEntry::Notice {
            kind: crate::app::NoticeKind::Status,
            text: COMPACTION_QUEUED_NOTICE.to_string(),
        },
        ChatEntry::User(display),
    ]
}

/// Route a non-command prompt: while the agent streams, Enter STEERS the
/// current run and Alt+Enter queues a follow-up (upstream 4475-4503); both
/// surface as pending-message display lines until the turn ends. Otherwise
/// the prompt starts a new run.
///
/// A STEERED / FOLLOW-UP message gets NO transcript entry here: upstream's
/// `prompt(..., {streamingBehavior})` only enqueues, and the user bubble
/// enters the chat later — through `message_start` — when the loop actually
/// delivers it. The dim pending list is likewise driven by the session's
/// authoritative `queue_update` snapshots ([`WorkerEvent::QueueUpdate`]), so
/// the optimistic push upstream never does would leave a "sent" bubble and a
/// phantom queue row behind when the message is only waiting. A prompt queued
/// behind a COMPACTION is the exception: there is no run to deliver it, so
/// the submit path owns its bubble plus the queued Status notice.
fn submit_prompt(
    app: &mut App,
    entries: &mut Vec<ChatEntry>,
    worker: &WorkerHandle,
    to_model: String,
    display: String,
    follow_up: bool,
) {
    match prompt_route(worker.is_streaming(), worker.is_compacting(), follow_up) {
        PromptRoute::Steer => {
            worker.steer(to_model);
            return;
        }
        PromptRoute::FollowUp => {
            worker.follow_up(to_model);
            return;
        }
        PromptRoute::QueueDuringCompaction => {
            // COMPACT-INPUT §5: the session would reject a direct prompt
            // while its `SESSION_COMPACTING` claim is held. Queue it in the
            // worker command channel (FIFO) and tell the user it will run
            // once the compaction completes. The queued run's echo still
            // needs the identity registration or it would render the input
            // a second time once the compaction releases.
            note_submitted_echo(&app.pending_echoes, &display);
            entries.extend(compaction_queued_entries(display));
            worker.submit(to_model);
            return;
        }
        PromptRoute::Submit => {}
    }
    // Register the bubble BEFORE the push so the echo can never be spent
    // against a later submit; see `App::pending_echoes`.
    note_submitted_echo(&app.pending_echoes, &display);
    entries.push(ChatEntry::User(display));
    worker.submit(to_model);
    if prompt_arms_working_label(
        worker.is_active(),
        worker.is_streaming() || worker.is_compacting(),
    ) {
        *app.working_message
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Some("Working".to_string());
    }
}

/// Whether a prompt submission must arm the optimistic `Working` label
/// (upstream arms the spinner on submit; `AgentSession` only reports
/// `agent_start`/`Working` once the worker thread has started the run).
///
/// This is the invariant behind the adaptive poll cadence: the ENTIRE
/// first-token window — from the submission, through worker boot / session
/// build / the request / time-to-first-token — must be covered by an
/// in-flight state, otherwise [`event_loop_poll_timeout`] would put the loop
/// in the idle regime and each run event could wait out an idle sleep
/// (measured as the "no spinner, nothing happens" startup lag). A live run
/// keeps the label it already has (a steer/follow-up is not a new
/// submission), and a dead worker (degraded headless UI) never arms one — its
/// failure path reports the error and clears the state.
pub fn prompt_arms_working_label(worker_active: bool, streaming: bool) -> bool {
    worker_active && !streaming
}

// ---------------------------------------------------------------------------
// Extension dispatcher: async extension calls (slash commands, shortcuts) run
// on a dedicated thread so the synchronous UI loop never blocks on a JS
// handler; outcomes surface as WorkerEvent::Status/Error lines.
// ---------------------------------------------------------------------------

/// Extension dispatcher request queue.
///
/// User-initiated control requests (`Command`/`Shortcut`) are never
/// coalesced or dropped. The queue is UNBOUNDED (`std::sync::mpsc::Sender`):
/// these sends run on the UI thread, which is also the consumer of the worker
/// event queue; a bounded queue would let the UI block while the dispatcher
/// blocks publishing a result back to that same UI, deadlocking both threads.
/// An unbounded `Sender::send` cannot block on capacity — its only failure is
/// a closed receiver (the dispatcher thread exited), in which case the request
/// is dropped and the UI keeps running. Ordering is FIFO; the dispatcher
/// observes `CompletionWake` as a payload-free token and resolves it to the
/// newest coalesced completion request, so a stale wake with an empty cell is
/// a no-op.
///
/// Completion consultations are the only per-keystroke producer and never
/// occupy a slot: they share a single latest-request cell plus at most one
/// outstanding wake token, so typing faster than the dispatcher can answer
/// always keeps just the current `(kind, prefix)` and drops stale ones.
impl ExtDispatcher {
    /// Control requests are sent from the UI thread; the unbounded channel
    /// makes this a non-blocking enqueue so a busy dispatcher can never freeze
    /// the TUI loop.
    pub(crate) fn dispatch_command(&self, name: String, args: String) {
        let _ = self.tx.send(ExtRequest::Command { name, args });
    }

    fn invoke_shortcut(&self, key: String) {
        let _ = self.tx.send(ExtRequest::Shortcut { key });
    }

    pub(crate) fn request_argument_completions(&self, command: String, prefix: String) {
        self.enqueue_completion(ExtRequest::ArgCompletions { command, prefix });
    }

    pub(crate) fn request_suggestions(&self, context_json: String) {
        self.enqueue_completion(ExtRequest::Suggestions { context_json });
    }

    /// Replace the single pending completion slot (latest wins: the request
    /// is keyed by the current kind/prefix, so anything older is stale) and
    /// wake the dispatcher only if no wake is already queued.
    fn enqueue_completion(&self, request: ExtRequest) {
        *self
            .pending_completion
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(request);
        if !self.wake_queued.swap(true, Ordering::SeqCst) {
            if self.tx.send(ExtRequest::CompletionWake).is_err() {
                // Dispatcher gone: release the token so a later request can
                // wake it (or the pending slot is simply discarded).
                self.wake_queued.store(false, Ordering::SeqCst);
            }
        }
    }
}

/// Rebuild the typed completion context from the serialized suggester
/// context (`{lines, cursorLine, cursorCol, prefix}`) so native providers
/// receive the same values the JS suggester receives. `cursor` is the byte
/// offset of the char column within `line`.
fn completion_context_from_json(context: &serde_json::Value) -> CompletionContext {
    let lines: Vec<String> = context
        .get("lines")
        .and_then(serde_json::Value::as_array)
        .map(|lines| {
            lines
                .iter()
                .filter_map(|line| line.as_str().map(String::from))
                .collect()
        })
        .unwrap_or_default();
    let cursor_line = context
        .get("cursorLine")
        .and_then(serde_json::Value::as_u64)
        .unwrap_or(0) as usize;
    let cursor_col = context
        .get("cursorCol")
        .and_then(serde_json::Value::as_u64)
        .unwrap_or(0) as usize;
    let line = lines.get(cursor_line).cloned().unwrap_or_default();
    let cursor = line
        .chars()
        .take(cursor_col)
        .map(char::len_utf8)
        .sum::<usize>();
    CompletionContext {
        prefix: context
            .get("prefix")
            .and_then(serde_json::Value::as_str)
            .unwrap_or("")
            .to_string(),
        line,
        cursor,
    }
}

/// Run one coalesced completion consultation (slash-command argument
/// completions or the `ui.addAutocompleteProvider` suggesters). Extracted
/// from the dispatcher loop so a wake token can replay the newest request
/// through the same JS-then-native merge path.
async fn dispatch_completion_request(
    request: ExtRequest,
    handle: Option<&Arc<ExtensionHandle>>,
    native_completions: &Arc<Mutex<Option<Arc<dyn CompletionService>>>>,
    events: &WorkerEventSender,
) {
    match request {
        ExtRequest::ArgCompletions { command, prefix } => {
            // One dispatcher tick runs both faces and merges them (JS
            // first, native after, first value wins); the reply keeps the
            // existing wire shape.
            let mut items: Vec<AutocompleteItem> = match handle {
                Some(handle) => match handle.argument_completions(&command, &prefix).await {
                    Ok(items) => items
                        .iter()
                        .filter_map(autocomplete_item_from_json)
                        .collect(),
                    Err(error) => {
                        // A JS provider error must not suppress native
                        // providers.
                        let _ = events.send(WorkerEvent::Error(format!(
                            "argument completions for /{command} failed: {error}"
                        )));
                        Vec::new()
                    }
                },
                None => Vec::new(),
            };
            let native_service = native_completions
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .clone();
            if let Some(service) = native_service {
                let native = service.argument_completions(&command, &prefix).await;
                items = merge_suggestion_items(
                    items,
                    native
                        .into_iter()
                        .map(autocomplete_item_from_service)
                        .collect(),
                );
            }
            let items = items.iter().map(autocomplete_item_to_json).collect();
            let _ = events.send(WorkerEvent::AutocompleteItems { prefix, items });
        }
        ExtRequest::Suggestions { context_json } => {
            let context: serde_json::Value =
                serde_json::from_str(&context_json).unwrap_or_default();
            // The suggester context carries the prefix the merge check
            // matches against.
            let prefix = context
                .get("prefix")
                .and_then(|prefix| prefix.as_str())
                .map(String::from)
                .unwrap_or_default();
            let mut items: Vec<AutocompleteItem> = match handle {
                Some(handle) => match handle.extension_suggestions(&context_json).await {
                    Ok(items) => items
                        .iter()
                        .filter_map(autocomplete_item_from_json)
                        .collect(),
                    Err(error) => {
                        // Native providers still run after a JS suggester
                        // failure.
                        let _ = events.send(WorkerEvent::Error(format!(
                            "extension suggestions failed: {error}"
                        )));
                        Vec::new()
                    }
                },
                None => Vec::new(),
            };
            let native_service = native_completions
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .clone();
            if let Some(service) = native_service {
                let completion_context = completion_context_from_json(&context);
                let native = service.suggest(&completion_context).await;
                items = merge_suggestion_items(
                    items,
                    native
                        .into_iter()
                        .map(autocomplete_item_from_service)
                        .collect(),
                );
            }
            let items = items.iter().map(autocomplete_item_to_json).collect();
            let _ = events.send(WorkerEvent::AutocompleteItems { prefix, items });
        }
        // Control requests are dispatched by the main loop.
        _ => {}
    }
}

/// Spawn the dispatcher thread; `None` when the thread cannot be started
/// (extension calls then degrade to a stderr notice).
///
/// The thread serves BOTH faces on one cadence: the JS runtime when `handle`
/// is present and the native [`CompletionService`] published in
/// `native_completions` (absent until the worker's session binds it, so a
/// JS-only run keeps exactly the previous behavior).
pub(crate) fn spawn_ext_dispatcher(
    handle: Option<Arc<ExtensionHandle>>,
    events: WorkerEventSender,
    native_completions: Arc<Mutex<Option<Arc<dyn CompletionService>>>>,
) -> Option<ExtDispatcher> {
    let (tx, rx) = std::sync::mpsc::channel::<ExtRequest>();
    let pending_completion = Arc::new(Mutex::new(None::<ExtRequest>));
    let wake_queued = Arc::new(AtomicBool::new(false));
    let dispatcher = ExtDispatcher {
        tx: tx.clone(),
        pending_completion: Arc::clone(&pending_completion),
        wake_queued: Arc::clone(&wake_queued),
    };
    let spawned = std::thread::Builder::new()
        .name("pir-ext-dispatch".to_owned())
        .spawn(move || {
            let runtime = match tokio::runtime::Builder::new_current_thread()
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
                // One deferred slot carries the newest completion request
                // whose wake could not be enqueued (the dispatcher is gone).
                // It is processed right after the current request, so it
                // cannot be stranded.
                let mut deferred: std::collections::VecDeque<ExtRequest> =
                    std::collections::VecDeque::new();
                loop {
                    let request = match deferred.pop_front() {
                        Some(request) => request,
                        None => match rx.recv() {
                            Ok(request) => request,
                            Err(_) => break,
                        },
                    };
                    // A wake carries no payload: resolve it to the newest
                    // coalesced completion request. A stale wake with an
                    // empty slot is a no-op.
                    let request = match request {
                        ExtRequest::CompletionWake => {
                            wake_queued.store(false, Ordering::SeqCst);
                            match pending_completion
                                .lock()
                                .unwrap_or_else(std::sync::PoisonError::into_inner)
                                .take()
                            {
                                Some(request) => request,
                                None => continue,
                            }
                        }
                        request => request,
                    };
                    let forwards_notifications = matches!(
                        &request,
                        ExtRequest::Command { .. } | ExtRequest::Shortcut { .. }
                    );
                    match request {
                        ExtRequest::Command { name, args } => {
                            if let Some(handle) = handle.as_ref() {
                                match handle.dispatch_command(&name, &args).await {
                                    Ok(outcome) => {
                                        if !outcome.ok {
                                            if let Some(error) = outcome.error {
                                                let _ = events.send(WorkerEvent::Error(error));
                                            }
                                        }
                                    }
                                    Err(error) => {
                                        let _ = events.send(WorkerEvent::Error(error.to_string()));
                                    }
                                }
                            }
                        }
                        ExtRequest::Shortcut { key } => {
                            if let Some(handle) = handle.as_ref() {
                                match handle.invoke_shortcut(&key).await {
                                    Ok(outcome) => {
                                        if !outcome.ok {
                                            if let Some(error) = outcome.error {
                                                let _ = events.send(WorkerEvent::Error(error));
                                            }
                                        }
                                    }
                                    Err(error) => {
                                        let _ = events.send(WorkerEvent::Error(error.to_string()));
                                    }
                                }
                            }
                        }
                        ExtRequest::ArgCompletions { .. } | ExtRequest::Suggestions { .. } => {
                            dispatch_completion_request(
                                request,
                                handle.as_ref(),
                                &native_completions,
                                &events,
                            )
                            .await;
                        }
                        ExtRequest::CompletionWake => {}
                    }
                    // Forward the worker-event-mappable side effects produced
                    // by a command/shortcut handler (custom entries and
                    // displayed custom messages surface as renderer-aware
                    // transcript entries). The drain is PARTIAL on purpose: it
                    // takes only the classes mapped below — the old full
                    // `drain_notifications()` swallowed every other
                    // notification and fabricated an `Idle` from it (which
                    // clears the working message + steering display, 2245).
                    // Everything else stays QUEUED for its owner: the UI's
                    // per-tick `is_presentation` drain (status line, widgets,
                    // dialogs, title, theme, editor text, …) and the session
                    // host's `is_actionable` drain (steer/followUp, model,
                    // thinking level, labels, compaction, …). No notification
                    // may be consumed here without being emitted below.
                    if forwards_notifications {
                        if let Some(handle) = handle.as_ref() {
                            for notification in
                                handle.take_notifications(|notification| match notification {
                                    pir_core::extensions::Notification::WorkingMessage(_)
                                    | pir_core::extensions::Notification::WorkingVisible(_)
                                    | pir_core::extensions::Notification::AppendEntry { .. }
                                    | pir_core::extensions::Notification::AppendUsage { .. }
                                    | pir_core::extensions::Notification::Notify { .. } => true,
                                    // Only a DISPLAYED custom message maps to
                                    // a real event here; a hidden one belongs
                                    // to the session host (steer/followUp
                                    // delivery + persistence) and must stay
                                    // queued.
                                    pir_core::extensions::Notification::SendMessage { payload } => {
                                        payload
                                            .get("message")
                                            .and_then(|message| message.get("display"))
                                            .and_then(serde_json::Value::as_bool)
                                            .unwrap_or(false)
                                    }
                                    _ => false,
                                })
                            {
                                let _ = events.send(match notification {
                                    pir_core::extensions::Notification::WorkingMessage(message) => {
                                        WorkerEvent::Working(Some(message))
                                    }
                                    pir_core::extensions::Notification::WorkingVisible(visible) => {
                                        WorkerEvent::WorkingVisible(visible)
                                    }
                                    pir_core::extensions::Notification::AppendEntry { payload } => {
                                        WorkerEvent::CustomEntry {
                                            payload,
                                            is_message: false,
                                        }
                                    }
                                    // `pi.appendUsage`: no transcript entry
                                    // (upstream renders only the cache-warming
                                    // notice); the footer's totals pick the
                                    // usage up from the persisted entry.
                                    pir_core::extensions::Notification::AppendUsage { payload } => {
                                        WorkerEvent::ExtensionUsage(payload)
                                    }
                                    pir_core::extensions::Notification::SendMessage { payload } => {
                                        // The predicate admits only
                                        // `display: true` payloads: render the
                                        // custom message.
                                        let message =
                                            payload.get("message").cloned().unwrap_or_default();
                                        WorkerEvent::CustomEntry {
                                            payload: message,
                                            is_message: true,
                                        }
                                    }
                                    other => worker_event_from_notification(other),
                                });
                            }
                        }
                    }
                    // Pick up the newest completion that arrived while this
                    // request ran and whose wake could not be enqueued (the
                    // queue was full). One per iteration keeps control
                    // requests flowing.
                    if let Some(request) = pending_completion
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner)
                        .take()
                    {
                        deferred.push_back(request);
                    }
                }
            });
        });
    spawned.ok().map(|_| dispatcher)
}

/// Normalize a crossterm key event into the upstream shortcut combo format
/// (`ctrl+shift+k`, `alt+enter`, `f5`, …) used by `pi.registerShortcut`.
fn key_combo_string(key: &KeyEvent) -> String {
    let mut parts: Vec<String> = Vec::new();
    if key.modifiers.contains(KeyModifiers::CONTROL) {
        parts.push("ctrl".to_string());
    }
    if key.modifiers.contains(KeyModifiers::ALT) {
        parts.push("alt".to_string());
    }
    if key.modifiers.contains(KeyModifiers::SHIFT) {
        parts.push("shift".to_string());
    }
    if key.modifiers.contains(KeyModifiers::SUPER) {
        parts.push("super".to_string());
    }
    let name = match key.code {
        KeyCode::Char(c) => c.to_lowercase().to_string(),
        KeyCode::Enter => "enter".to_string(),
        KeyCode::Esc => "esc".to_string(),
        KeyCode::Tab => "tab".to_string(),
        KeyCode::Backspace => "backspace".to_string(),
        KeyCode::Up => "up".to_string(),
        KeyCode::Down => "down".to_string(),
        KeyCode::Left => "left".to_string(),
        KeyCode::Right => "right".to_string(),
        KeyCode::Home => "home".to_string(),
        KeyCode::End => "end".to_string(),
        KeyCode::PageUp => "pageup".to_string(),
        KeyCode::PageDown => "pagedown".to_string(),
        KeyCode::F(number) => format!("f{number}"),
        other => format!("{other:?}").to_lowercase(),
    };
    parts.push(name);
    parts.join("+")
}

/// Match `key` against the cached JS extension shortcuts and the Rust-backed
/// native plugin shortcuts, dispatching the hit on the owning thread. Returns
/// `true` when the key was consumed by a plugin binding.
pub(crate) fn try_extension_shortcut(key: &KeyEvent, app: &App, worker: &WorkerHandle) -> bool {
    let combo = key_combo_string(key);
    if let Some(dispatcher) = &app.ext_dispatcher {
        let matches_js = {
            let shortcuts = app
                .extension_shortcuts
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            shortcuts
                .iter()
                .any(|shortcut| shortcut.key.eq_ignore_ascii_case(&combo))
        };
        if matches_js {
            dispatcher.invoke_shortcut(combo);
            return true;
        }
    }
    let matches_native = {
        let shortcuts = app
            .native_shortcuts
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        shortcuts
            .iter()
            .any(|shortcut| shortcut.key.eq_ignore_ascii_case(&combo))
    };
    if matches_native {
        // The handler runs on the worker (it may await a modal overlay); the
        // key is consumed even when the worker is gone so it never leaks into
        // the editor as literal text.
        let _ = worker.invoke_plugin_shortcut(combo);
        true
    } else {
        false
    }
}

impl CommandProvider for ExtensionCommandProvider {
    fn commands(&self) -> Vec<SlashCommand> {
        self.handle
            .command_defs()
            .into_iter()
            .map(|def| SlashCommand::new(def.name, def.description.unwrap_or_default()))
            .collect()
    }
}

impl CommandProvider for NativeCommandProvider {
    fn commands(&self) -> Vec<SlashCommand> {
        self.commands.clone()
    }
}

impl TerminalModeOps for RealTerminalModeOps {
    fn enable_raw_mode(&mut self) -> std::io::Result<()> {
        enable_raw_mode()
    }

    fn disable_raw_mode(&mut self) -> std::io::Result<()> {
        disable_raw_mode()
    }

    fn disable_quick_edit(&mut self) {
        crate::stdin_buffer::disable_windows_quick_edit();
    }

    fn restore_quick_edit(&mut self) {
        crate::stdin_buffer::restore_windows_quick_edit();
    }

    fn enable_vt_input(&mut self) {
        let _ = crate::stdin_buffer::enable_windows_vt_input();
    }

    fn restore_vt_input(&mut self) {
        crate::stdin_buffer::restore_windows_vt_input();
    }
}

/// `App::new`'s console-mode startup: raw mode first, then the QuickEdit
/// clear (which must observe the console mode after raw mode cleared
/// line/echo/processed). Raw-mode failure is fatal; QuickEdit is best-effort.
#[doc(hidden)]
pub fn startup_terminal_modes(ops: &mut dyn TerminalModeOps) -> std::io::Result<()> {
    ops.enable_raw_mode()?;
    ops.disable_quick_edit();
    Ok(())
}

/// The `PIR_TUI_VT_INPUT=1` opt-in step, after raw mode (and after the
/// alternate-screen/mouse setup at the call site).
#[doc(hidden)]
pub fn enable_vt_input_if(ops: &mut dyn TerminalModeOps, opt_in: bool) {
    if opt_in {
        ops.enable_vt_input();
    }
}

/// Teardown: disable raw mode FIRST (crossterm restores
/// line/echo/processed), then restore the two opt-in console bits on the
/// freshly read mode. VT input is restored too — the happy-path `cleanup`
/// used to restore only QuickEdit, leaving `ENABLE_VIRTUAL_TERMINAL_INPUT`
/// set in the parent console when `PIR_TUI_VT_INPUT=1` enabled it (P3-新-1).
#[doc(hidden)]
pub fn teardown_terminal_modes(ops: &mut dyn TerminalModeOps) -> std::io::Result<()> {
    let raw = ops.disable_raw_mode();
    ops.restore_vt_input();
    ops.restore_quick_edit();
    raw
}

/// Normal-exit teardown. `fullscreenExitOutput` decides what the primary
/// screen keeps (upstream `stopInteractiveTui`): `transcript` (default)
/// dumps the last painted frame below the shell's restored content, while
/// `resume-hint` leaves the alt screen without a transcript (the shell's own
/// `?1049l` restore — upstream `ui.stop({ preserveScreen: true })`).
pub(crate) fn cleanup(app: &mut App) -> pir_core::Result<()> {
    let mut out = std::io::stdout();
    cleanup_terminal_surface(
        &mut app.core,
        app.fullscreen,
        app.exit_output,
        &mut RealTerminalModeOps,
        &mut out,
    )
}

/// [`cleanup`]'s body over the pieces it touches. `#[doc(hidden)]` seam: an
/// integration test drives it with a captured output sink and a recording
/// [`TerminalModeOps`], so deleting a console-mode restore call (or restoring
/// before `disable_raw_mode`) turns that test red without a real TTY.
#[doc(hidden)]
pub fn cleanup_terminal_surface(
    core: &mut TuiCore,
    fullscreen: bool,
    exit_output: FullscreenExitOutput,
    ops: &mut dyn TerminalModeOps,
    out: &mut dyn Write,
) -> pir_core::Result<()> {
    use crossterm::cursor::Show;
    // Teardown routes through the core: `stop` drains the bounded writer
    // queue, clears the OSC status, places the cursor below the last frame
    // (upstream `beforeTerminalStop`) and closes the writer, so no queued
    // frame can interleave with the surface restore below (or land on the
    // restored main screen after it).
    core.stop();
    // FIX-B05: the happy-path teardown does not go through
    // `cleanup_terminal`, so it runs the same raw-mode/VT/QuickEdit restore
    // sequence here (idempotent: a no-op when `App::new` captured nothing).
    let _ = teardown_terminal_modes(ops);
    let transcript_dump = fullscreen && exit_output == FullscreenExitOutput::Transcript;
    let _ = out.execute(LeaveAlternateScreen);
    // Leave a clean console: the terminal's restored screen may still hold
    // the shell's pre-TUI output or a reused alternate buffer. The transcript
    // dump (when enabled) is written after this clear, at the top.
    let _ = out.execute(Clear(ClearType::All));
    let _ = out.execute(MoveTo(0, 0));
    // The shell owns the cursor after the TUI stops; it must be visible
    // again (upstream `stop()` → `terminal.showCursor()`).
    let _ = out.execute(Show);
    if transcript_dump {
        // P0.3: with the windowed viewport on, the painted screen is the
        // visible window and the materialized TRANSCRIPT is the undecorated
        // band frame (the corpus) — dumping that keeps the upstream
        // `fullscreenExitOutput=transcript` shape (the whole transcript on
        // small sessions; the materialized window's blocks, oldest to
        // newest, on a huge one).
        // PIR-TUI-040: the slice is BORROWED (`last_screen_lines` is the only
        // owed copy) and the rows stream through a bounded scratch buffer, so
        // a huge materialized band costs the same bytes without a second copy
        // of every row and without one message-sized `String`. The emitted
        // byte stream is unchanged: leading `\r`, `\r\n` separators, trailing
        // `\r\n`.
        let screen_lines;
        let lines: &[String] = if core.windowed_viewport() {
            core.last_frame_lines()
        } else {
            screen_lines = core.last_screen_lines();
            &screen_lines
        };
        let _ = write_transcript_dump(out, lines);
    }
    let _ = out.execute(DisableBracketedPaste);
    let _ = out.execute(DisableMouseCapture);
    // Idempotent: `core.stop` closed the writer; this covers a stop that
    // returned early (empty frame) and documents the teardown order.
    core.terminal().close_writer();
    // L10: the happy path bypasses `cleanup_terminal` (the restore guard is
    // disarmed right after this call), so the host's original signal
    // dispositions must be restored here too. Without this an in-process
    // embedder keeps the TUI's handlers after `run` returns and its Ctrl-C is
    // swallowed for the process lifetime.
    restore_termination_signal_handlers();
    Ok(())
}
