use super::*;

// ---------------------------------------------------------------------------
// Server state
// ---------------------------------------------------------------------------

/// The directory context a session was built with. `get_commands` enumerates
/// prompt templates and skills from THIS context (upstream
/// `session.resourceLoader.getSkills()` / `session.promptTemplates`), not from
/// whatever the process environment says at command time — a mid-process
/// agent-dir change must not make an attached session advertise another
/// directory's commands.
#[derive(Clone)]
pub(super) struct SessionResourceEnv {
    pub(super) cwd: PathBuf,
    pub(super) agent_dir: PathBuf,
}

/// Live RPC server state: session directory plus the currently attached
/// session.
pub(super) struct RpcServerState {
    pub(super) session_dir: PathBuf,
    pub(super) factory: SessionFactory,
    pub(super) session: Arc<RwLock<Option<Arc<AgentSession>>>>,
    /// Wakes the serve loop when an extension's `ctx.shutdown()` ended the
    /// host (upstream `shutdownHandler` + `checkShutdownRequested`): the loop
    /// then exits through the normal teardown. `notify_one` stores a permit,
    /// so a request raised between read-loop iterations is never lost.
    pub(super) shutdown_signal: Arc<tokio::sync::Notify>,
    /// The directory context of the attached session (see
    /// [`SessionResourceEnv`]), bound when the session is built or its storage
    /// is swapped. `None` = no session yet.
    pub(super) resource_env: Arc<std::sync::RwLock<Option<SessionResourceEnv>>>,
    /// Streaming claim for the attached session, taken synchronously by the
    /// `prompt` handler before it responds: two rapid prompts can never both
    /// be acknowledged (`AgentSession::prompt` would only reject the second
    /// from inside its spawned task — too late for the response).
    pub(super) prompt_claim: Arc<AtomicBool>,
    /// Exclusive claim for one session-storage replacement (`new_session`,
    /// `switch_session`, fork/clone). Held from the abort/settle of the
    /// in-flight run through the swap so no prompt can start against the
    /// outgoing transcript and two replacements cannot interleave.
    pub(super) storage_claim: Arc<AtomicBool>,
    /// Strong handle to the session-event forwarder's sender. The subscriber
    /// closure holds only a `Weak`, so a session whose event list outlives
    /// the RPC host (a detached background delivery keeps it alive) cannot
    /// keep the forwarder thread — and its `Out` clone — alive. Dropping this
    /// at teardown closes the line channel and releases the writer.
    pub(super) session_event_tx:
        std::sync::Mutex<Option<Arc<std::sync::mpsc::SyncSender<OutWire>>>>,
}

impl RpcServerState {
    pub(super) fn new(session_dir: PathBuf, factory: SessionFactory) -> Self {
        Self {
            session_dir,
            factory,
            session: Arc::new(RwLock::new(None)),
            shutdown_signal: Arc::new(tokio::sync::Notify::new()),
            resource_env: Arc::new(std::sync::RwLock::new(None)),
            prompt_claim: Arc::new(AtomicBool::new(false)),
            storage_claim: Arc::new(AtomicBool::new(false)),
            session_event_tx: std::sync::Mutex::new(None),
        }
    }

    /// Wait until every session event queued so far has reached stdout.
    ///
    /// `agent_settled` travels `subscriber → line_tx → forwarder → out.tx`,
    /// so a barrier written to `out.tx` can be answered while the forwarder
    /// still holds the settled line behind it — which is how the abort
    /// response used to overtake its own `agent_settled` under load. Queueing
    /// the barrier on `line_tx` instead puts it behind every session event
    /// already emitted, and the forwarder's FIFO order carries that
    /// sequencing into the writer.
    ///
    /// `line_tx` is a blocking std channel: sending from a worker would park
    /// it when the client stalls, so the send goes to the blocking pool.
    ///
    /// Both halves are BOUNDED (see [`SESSION_EVENT_FLUSH_TIMEOUT`]): a client
    /// that stopped reading stdout must degrade the courtesy ordering, never
    /// hang the command that awaits it.
    pub(super) async fn flush_session_events(&self) {
        let Some(line_tx) = self
            .session_event_tx
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
        else {
            // No attached session (or teardown already dropped the bridge):
            // there are no session events to order against.
            return;
        };
        let (done, wait) = tokio::sync::oneshot::channel();
        let queued = tokio::time::timeout(
            SESSION_EVENT_FLUSH_TIMEOUT,
            tokio::task::spawn_blocking(move || {
                let _ = line_tx.send(OutWire::Barrier(done));
            }),
        )
        .await;
        match queued {
            // The barrier is queued behind every already-emitted event; wait
            // for the forwarder to write it, still bounded.
            Ok(Ok(())) => {
                if tokio::time::timeout(SESSION_EVENT_FLUSH_TIMEOUT, wait)
                    .await
                    .is_err()
                {
                    tracing::warn!(
                        "session-event barrier not drained in {:?}; the response proceeds unordered",
                        SESSION_EVENT_FLUSH_TIMEOUT
                    );
                }
            }
            Ok(Err(error)) => {
                tracing::warn!(%error, "session-event barrier task failed; the response proceeds unordered");
            }
            Err(_) => {
                // The blocking task is stuck on a full line channel: it will
                // complete once the client drains, and the response must not
                // wait for that.
                tracing::warn!(
                    "session-event barrier could not be queued within {:?}; the response proceeds unordered",
                    SESSION_EVENT_FLUSH_TIMEOUT
                );
            }
        }
    }

    /// Drop the attached session's event-forwarder sender, closing its line
    /// channel (see the field docs).
    pub(super) fn clear_session_event_sender(&self) {
        self.session_event_tx
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .take();
    }

    /// Emit one upstream `extension_error` frame per handler failure
    /// (PIR-BIN-138; upstream `rpc-mode.ts:370-372`:
    /// `{type:"extension_error", extensionPath, event, error}`).
    ///
    /// `extensionPath` is upstream's display path for the extension that
    /// threw. pir identifies an extension by the sanitized identity the
    /// runtime records at load (`extension_identity`: the part that names the
    /// extension, never the user's home directory), so that identity is what
    /// the frame carries; an id with no identity (a dispatch-level failure
    /// recorded with id 0) falls back to the raw id.
    ///
    /// The frames ride the session-event bridge (`line_tx`) so they stay
    /// ordered behind the events already emitted on the same request; without
    /// a bridge (no attached session) they are dropped, exactly like a
    /// session event.
    pub(super) async fn emit_extension_errors(&self, errors: &[crate::extensions::EventError]) {
        if errors.is_empty() {
            return;
        }
        let Some(line_tx) = self
            .session_event_tx
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
        else {
            return;
        };
        let identities: Vec<Option<String>> = errors
            .iter()
            .map(|error| {
                self.session
                    .read()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .as_ref()
                    .and_then(|session| session.extensions_handle())
                    .and_then(|extensions| extensions.extension_identity(error.ext_id))
            })
            .collect();
        let frames: Vec<Value> = errors
            .iter()
            .zip(identities)
            .map(|(error, identity)| {
                json!({
                    "type": "extension_error",
                    "extensionPath": identity
                        .unwrap_or_else(|| format!("extension#{}", error.ext_id)),
                    "event": error.event,
                    "error": error.error,
                })
            })
            .collect();
        let queued = tokio::task::spawn_blocking(move || {
            for frame in frames {
                if line_tx.send(OutWire::Value(frame)).is_err() {
                    break;
                }
            }
        })
        .await;
        let _ = queued;
    }

    /// Bind `get_commands`' discovery context to a session's cwd and the agent
    /// dir in effect when that session was built.
    pub(super) fn bind_resource_env(&self, cwd: impl Into<PathBuf>) {
        let env = SessionResourceEnv {
            cwd: cwd.into(),
            agent_dir: crate::coding_agent::context::agent_dir(),
        };
        *self
            .resource_env
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(env);
    }

    /// Move an existing binding to a new cwd, KEEPING the agent dir it was
    /// bound with: a storage swap (`new_session`/`switch_session`/fork) is a
    /// session-identity change, not an agent-dir change, so it must not
    /// re-resolve the environment. Without a binding there is nothing to
    /// keep, so the live values are used.
    pub(super) fn rebind_resource_cwd(&self, cwd: impl Into<PathBuf>) {
        let cwd = cwd.into();
        let mut slot = self
            .resource_env
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        match slot.as_mut() {
            Some(env) => env.cwd = cwd,
            None => {
                *slot = Some(SessionResourceEnv {
                    cwd,
                    agent_dir: crate::coding_agent::context::agent_dir(),
                })
            }
        }
    }

    /// The cwd of the attached session's bound resource context.
    ///
    /// The phone file helpers need the same confined root the parent host
    /// uses. `resource_env` is bound whenever a session is built or its
    /// storage is swapped; if no session is attached yet (the handlers call
    /// `attached()` first, so this is only a defensive fallback), the process
    /// cwd is the best available root.
    #[cfg(feature = "phone")]
    fn attached_cwd(&self) -> PathBuf {
        self.resource_env
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .as_ref()
            .map(|env| env.cwd.clone())
            .unwrap_or_else(|| std::env::current_dir().unwrap_or_else(|_| PathBuf::from(".")))
    }

    /// Dispatch one command. Returns `Err` when the response could not be
    /// delivered (the output writer died); the serve loop then ends instead of
    /// reading further commands into a closed channel.
    pub(super) async fn dispatch(&self, value: Value, out: &Out) -> Result<(), String> {
        let id = value.get("id").and_then(Value::as_str).map(str::to_owned);
        // The wire value of `type` is kept alongside the string form the
        // dispatch matches on. Upstream echoes `command.type` as-is in the
        // unknown-command response (`rpc-mode.ts:722-724`: a JSON `123` answers
        // `command: 123`, a missing field answers `command: undefined`), so a
        // client that sent the wrong shape can see what it actually sent.
        // Collapsing to `""` erased that and produced `Unknown command: ` with
        // nothing after the colon.
        let raw_command = value.get("type").cloned();
        let command = raw_command
            .as_ref()
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_owned();

        // Extension UI replies (upstream rpc-mode.ts `handleInputLine`):
        // correlate the id back to the pending dialog and resolve its
        // `ctx.ui` promise. Unknown ids / no attached runtime are silently
        // dropped (upstream ignores them too). Not a command: no response
        // frame.
        if command == "extension_ui_response" {
            let request_id = id.unwrap_or_default();
            let reply = extension_ui_response_value(&value);
            match self.attached() {
                Ok(session) => {
                    // Routes a JS dialog to the runtime, a native `UiService`
                    // dialog to the host's NativeDialogCell by its reserved id.
                    if !session.respond_dialog(&request_id, reply) {
                        eprintln!(
                            "pir rpc: extension_ui_response for {request_id} dropped: no matching dialog"
                        );
                    }
                }
                Err(_) => {
                    eprintln!(
                        "pir rpc: extension_ui_response for {request_id} dropped: no attached session"
                    );
                }
            }
            return Ok(());
        }

        // `slash-command` (the phone/pool vocabulary): a registered plugin
        // command runs and answers `{source:"extension", text}`; any other
        // `/text` is a prompt (skills/templates expand on the prompt path).
        // The phone pool forwards its child's `slash-command` verbatim, so
        // `/mode` works inside a parallel session too.
        if command == "slash-command" {
            let session = self.attached()?;
            let text = value
                .get("text")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_owned();
            match session.run_slash_command(&text).await {
                Ok(crate::agent_session::SlashCommandResult::Plugin { text }) => {
                    return out
                        .response(
                            id.as_deref(),
                            "slash_command",
                            Ok(Some(json!({ "source": "extension", "text": text }))),
                        )
                        .await;
                }
                Ok(crate::agent_session::SlashCommandResult::Prompt { text }) => {
                    let mut rewritten = value.clone();
                    rewritten["text"] = json!(text);
                    match self.handle_prompt(&rewritten, out).await {
                        Ok(()) => return Ok(()),
                        Err(error) => {
                            return out
                                .response(id.as_deref(), "slash_command", Err(error))
                                .await;
                        }
                    }
                }
                Err(error) => {
                    return out
                        .response(id.as_deref(), "slash_command", Err(error))
                        .await;
                }
            }
        }

        // `prompt` responds before the (async) run starts so its response line
        // precedes the event stream.
        if command == "prompt" {
            match self.handle_prompt(&value, out).await {
                Ok(()) => return Ok(()),
                Err(error) => {
                    // Upstream has no "dropped" disposition: a rejected prompt
                    // is a plain error response (rpc-mode.ts preflight).
                    return out.response(id.as_deref(), "prompt", Err(error)).await;
                }
            }
        }

        let outcome = match command.as_str() {
            "hello" => Ok(Some(json!({
                "version": crate::protocol::PROTOCOL_VERSION,
                "protocol": "pir-rpc-jsonl",
            }))),
            "list" => self.handle_list(),
            "create" => self.handle_create(&value, out).await,
            "attach" => self.handle_attach(&value, out).await,
            "steer" => self.handle_steer(&value),
            "follow_up" => self.handle_follow_up(&value),
            // Upstream `abort` answers with bare success (no data payload) AND
            // only once the session is idle (upstream rpc-mode.ts:2498-2508
            // awaits `waitForIdle()`: "Abort the current operation and wait
            // for the session to become idle before responding"). The response
            // is the barrier the contract promises, so a client that reacts to
            // it may prompt again immediately: without the wait the run is
            // still claimed for the ~14-230 ms settle window, where a plain
            // prompt is rejected with "Agent is already processing"
            // (PIR-BIN-073) and an accepted `steer`/`followUp` is parked in
            // the inbox until the NEXT prompt and then inserted AFTER that
            // prompt's message (out of order, and never delivered if no later
            // prompt starts a run). `docs/remote.md` states the user-facing
            // half: `abort` cancels the run on the same command surface the
            // TUI and server transports share.
            //
            // `AgentSession::abort` itself stays synchronous: the TUI's Esc
            // path (`crates/pir-tui/src/terminal.rs` `WorkerCommand::Abort`) and the
            // phone/SDK hosts keep the immediate signal flip their own
            // responsiveness depends on; only this RPC surface adopts the
            // await-idle contract.
            "abort" => {
                let session = self.attached()?;
                session.abort();
                // Bounded: a tool that ignores the abort signal must not hang
                // the command (the client's own `abort` request) forever. The
                // response still reports success — the request was accepted —
                // and the session keeps settling on its own.
                let _ = session.wait_until_idle_timeout(RPC_SETTLE_TIMEOUT).await;
                // Being idle is not the same as having published it: the run
                // releases its claim when it settles, and the `agent_settled`
                // announcing that settlement leaves the session's subscriber
                // synchronously but reaches stdout through the forwarder
                // thread. A response queued on `out.tx` therefore overtakes
                // it; the barrier goes on the SAME bridge instead, so it only
                // answers once the settled line has been written.
                self.flush_session_events().await;
                Ok(None)
            }
            // Legacy kebab-case alias: bare success, no state snapshot.
            "get-state" => {
                self.attached()?;
                Ok(None)
            }
            "compact" => {
                let outcome = self.handle_compact(&value).await;
                // `compaction_start`/`compaction_end` (and a settle emitted by
                // an aborted run) travel the session bridge; the response
                // must not overtake them.
                self.flush_session_events().await;
                outcome
            }
            "reload" => self.handle_reload().await,
            // -----------------------------------------------------------------
            // Session-control surface (upstream rpc-mode.ts command list)
            // -----------------------------------------------------------------
            "clear_queue" => self.handle_clear_queue().await,
            "set_model" => self.handle_set_model(&value).await,
            "cycle_model" => self.handle_cycle_model().await,
            "get_available_models" => self.handle_available_models(),
            "set_thinking_level" => self.handle_set_thinking_level(&value).await,
            "cycle_thinking_level" => self.handle_cycle_thinking_level().await,
            "get_available_thinking_levels" => self.handle_available_thinking_levels(),
            "set_steering_mode" => self.handle_set_steering_mode(&value),
            "set_follow_up_mode" => self.handle_set_follow_up_mode(&value),
            "set_auto_compaction" => self.handle_set_auto_compaction(&value),
            "set_auto_retry" => self.handle_set_auto_retry(&value),
            "abort_retry" => self.handle_abort_retry(),
            "bash" => self.handle_bash(&value).await,
            "abort_bash" => self.handle_abort_bash(),
            "get_session_stats" => self.handle_session_stats().await,
            "get_state" => self.handle_get_state().await,
            "export_html" => self.handle_export_html(&value).await,
            "new_session" => {
                let outcome = self.handle_new_session(&value).await;
                self.flush_session_events().await;
                outcome
            }
            "switch_session" => {
                let outcome = self.handle_switch_session(&value).await;
                self.flush_session_events().await;
                outcome
            }
            "fork" => {
                let outcome = self.handle_fork(&value).await;
                self.flush_session_events().await;
                outcome
            }
            "clone" => {
                let outcome = self.handle_clone().await;
                self.flush_session_events().await;
                outcome
            }
            "get_fork_messages" => self.handle_get_fork_messages().await,
            "get_entries" => self.handle_get_entries(&value).await,
            "get_tree" => self.handle_get_tree().await,
            "get_last_assistant_text" => self.handle_last_assistant_text().await,
            "set_session_name" => self.handle_set_session_name(&value).await,
            "get_messages" => self.handle_get_messages(&value).await,
            "get_commands" => self.handle_get_commands(),
            // Phone host parity for pool children: the Files page uses the
            // same bounded, cwd-confined helpers the parent host answers.
            // Without the phone feature these commands are unknown.
            #[cfg(feature = "phone")]
            "phone_read_file" => {
                self.attached()?;
                let cwd = self.attached_cwd();
                let requested = value.get("path").and_then(Value::as_str).unwrap_or("");
                let offset = value
                    .get("offset")
                    .and_then(Value::as_u64)
                    .and_then(|number| usize::try_from(number).ok());
                let limit = value
                    .get("limit")
                    .and_then(Value::as_u64)
                    .and_then(|number| usize::try_from(number).ok());
                Ok(Some(
                    crate::plugins::builtin::phone::session::phone_read_file_json(
                        &cwd, requested, offset, limit,
                    ),
                ))
            }
            #[cfg(feature = "phone")]
            "phone_list_dir" => {
                self.attached()?;
                let cwd = self.attached_cwd();
                let requested = value.get("path").and_then(Value::as_str).unwrap_or("");
                Ok(Some(
                    crate::plugins::builtin::phone::session::phone_list_dir_json(&cwd, requested),
                ))
            }
            // -----------------------------------------------------------------
            // Background tool-call surface (pir extension; NOT part of
            // upstream's rpc-mode.ts command list —
            // `TOOL-BACKGROUND-SCOPE.md` §2.5)
            // -----------------------------------------------------------------
            "background_calls" => self.handle_background_calls(),
            "abort_background" => self.handle_abort_background(&value),
            "abort_all_background" => self.handle_abort_all_background(),
            other => {
                // Unknown command: answer with the client's raw `type` value in
                // `command`, exactly as upstream does (`rpc-mode.ts:722-724`).
                // Going through the `&str` path would send `""` for a
                // non-string or missing `type`, which hides what was sent.
                let echoed = unknown_command_wire(raw_command.as_ref(), other);
                let response = out
                    .send(response_value_with(
                        id.as_deref(),
                        echoed.clone(),
                        CommandOutcome::Err(unknown_command_message(echoed.as_ref())),
                    ))
                    .await;
                if !self.run_in_flight() && self.take_extension_shutdown_request() {
                    self.shutdown_signal.notify_one();
                }
                return response;
            }
        };
        let response = out.response(id.as_deref(), &command, outcome).await;
        // `ctx.shutdown()` raised while idle ends the host after the command
        // has answered (upstream `checkShutdownRequested` after
        // `handleCommand`, rpc-mode.ts:746/789). While a run is still
        // streaming the request must NOT be consumed here: a command can
        // arrive mid-run (one task per input line), and taking the queued
        // request would let the serve loop tear the session down before the
        // run settles. The `agent_settled` observer above owns that case —
        // it is the only consumer while a run is in flight.
        if !self.run_in_flight() && self.take_extension_shutdown_request() {
            self.shutdown_signal.notify_one();
        }
        response
    }

    /// Whether a prompt run is in flight (or acknowledged and about to start).
    /// The command path uses it to leave a `ctx.shutdown()` request to the
    /// `agent_settled` observer while the run is streaming: consuming it here
    /// would end the host before the run settles. The synchronous
    /// `prompt_claim` covers the window between the `prompt` response and the
    /// spawned run task publishing `is_streaming`.
    pub(super) fn run_in_flight(&self) -> bool {
        self.prompt_claim.load(Ordering::SeqCst)
            || self.storage_claim.load(Ordering::SeqCst)
            || self.attached().is_ok_and(|session| session.is_streaming())
    }

    /// Take the exclusive session-storage replacement claim for one command.
    /// Fails when another replacement is already in progress; the returned
    /// guard releases the claim on every exit path.
    pub(super) fn begin_storage_replacement(&self) -> Result<StorageClaimGuard, String> {
        self.storage_claim
            .compare_exchange(false, true, Ordering::SeqCst, Ordering::SeqCst)
            .map(|_| StorageClaimGuard(Arc::clone(&self.storage_claim)))
            .map_err(|_| {
                "another session switch is already in progress; retry after it settles".to_owned()
            })
    }

    /// Settle any in-flight run/compaction before a storage replacement: abort
    /// it and wait for the session claim to release, so the outgoing
    /// transcript has its terminal (possibly aborted) assistant message
    /// persisted before the manager is swapped out
    /// (upstream `teardownCurrent`: "Settle any active response first so the
    /// aborted turn … is persisted to the outgoing session before it is
    /// replaced").
    ///
    /// A prompt that was acknowledged but whose spawned run has not claimed
    /// the session yet cannot be reached by `abort()`; reject the replacement
    /// instead of swapping under it (the prompt would otherwise be appended
    /// to the replacement transcript).
    pub(super) async fn settle_before_storage_replacement(
        &self,
        session: &Arc<AgentSession>,
    ) -> Result<(), String> {
        // A freshly acknowledged prompt can still be between the response and
        // its spawned run's session claim. Give that hand-off a moment; if the
        // run becomes visible, abort it like any other in-flight run.
        let mut waited_ms = 0u32;
        while self.prompt_claim.load(Ordering::SeqCst)
            && !session.is_streaming()
            && !session.is_compacting()
        {
            if waited_ms >= 100 {
                return Err("agent is starting a prompt; retry after agent_settled".to_owned());
            }
            tokio::time::sleep(Duration::from_millis(2)).await;
            waited_ms += 2;
        }
        if session.is_streaming() || session.is_compacting() {
            session.abort();
            // A tool that ignores the abort signal must not hang the storage
            // swap forever: refuse the replacement instead of hanging.
            if !session.wait_until_idle_timeout(RPC_SETTLE_TIMEOUT).await {
                return Err(format!(
                    "timed out waiting for the run to settle ({}s); the session was not replaced",
                    RPC_SETTLE_TIMEOUT.as_secs()
                ));
            }
        }
        Ok(())
    }

    /// Whether an extension asked `session` to exit: the session-level latch
    /// (recorded when the session consumer drained
    /// `Notification::ShutdownRequest`) or a still-queued request. One-shot: a
    /// `true` consumes the request.
    pub(super) fn take_extension_shutdown_request(&self) -> bool {
        let Ok(session) = self.attached() else {
            return false;
        };
        take_session_shutdown_request(&session)
    }

    pub(super) fn attached(&self) -> Result<Arc<AgentSession>, String> {
        self.session
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
            .ok_or_else(|| "no attached session; send attach or create first".to_owned())
    }

    /// Steer a message into the attached session (upstream `steer`).
    ///
    /// The answer is `disposition: "queued"` — unconditionally. Upstream's
    /// `_queueUserInput` returns `"queued"` on every path that reaches the
    /// steer/follow-up queue (`agent-session.ts:2411`) and `"handled"` only
    /// when an extension input handler consumed the message. pir used to answer
    /// from `is_busy()`, so an idle session reported `"handled"` for a message
    /// that had in fact been parked in the queue.
    ///
    /// `images` ride the queued user message (upstream
    /// `session.steer(command.message, command.images, …)`,
    /// `rpc-mode.ts:437-445`); a base64 image used to be dropped here, so the
    /// model received the text alone.
    pub(super) fn handle_steer(&self, value: &Value) -> CommandOutcome {
        let session = self.attached()?;
        let text = message_text(value);
        let images = inline_image_blocks(&prompt_images(value));
        if images.is_empty() {
            session.steer(&text);
        } else {
            session.steer_message(crate::agent_session::user_message(&text, images));
        }
        Ok(Some(json!({ "disposition": "queued" })))
    }

    /// Follow-up variant of [`Self::handle_steer`] (upstream `follow_up`).
    pub(super) fn handle_follow_up(&self, value: &Value) -> CommandOutcome {
        let session = self.attached()?;
        let text = message_text(value);
        let images = inline_image_blocks(&prompt_images(value));
        if images.is_empty() {
            session.follow_up(&text);
        } else {
            session.follow_up_message(crate::agent_session::user_message(&text, images));
        }
        Ok(Some(json!({ "disposition": "queued" })))
    }

    pub(super) fn handle_list(&self) -> CommandOutcome {
        // Best-effort discovery like upstream `SessionManager.list`: only
        // files that parse as a pi session header are listed.
        let sessions =
            crate::session_manager::SessionManager::list_sessions(&self.session_dir, None)
                .into_iter()
                .map(|summary| {
                    json!({
                        "id": summary.id,
                        "path": summary.path.to_string_lossy(),
                        "cwd": summary.cwd,
                    })
                })
                .collect::<Vec<_>>();
        Ok(Some(json!({ "sessions": sessions })))
    }

    pub(super) fn resolve_session_file(&self, name: &str) -> crate::Result<SessionManager> {
        // Tail-first like the TUI/print hosts (`open_session_tail_first`): a
        // huge session attaches with only a bounded tail window resident, and
        // every whole-session RPC read below widens on demand. A session that
        // fits the page caps — or a legacy file the paged open refuses — opens
        // fully, so behavior is unchanged for it.
        let as_path = Path::new(name);
        let path = if as_path.exists() {
            as_path.to_path_buf()
        } else {
            let with_extension = self.session_dir.join(format!("{name}.jsonl"));
            if with_extension.exists() {
                with_extension
            } else {
                // Accept the same exact-id / unique-prefix references as the
                // CLI `--session <ID_OR_PATH>` instead of requiring a path.
                crate::coding_agent::session_resolve::resolve_session_path(
                    name,
                    Path::new(&current_cwd_string()),
                    &self.session_dir,
                )?
            }
        };
        let mut manager = crate::coding_agent::session_resolve::open_session_tail_first_with(
            &path,
            // A resumed session keeps writing into the host's CUSTOM session
            // directory: the RPC `fork {entryId}` branches through the
            // manager's own storage dir, which without this derives the
            // header cwd's global store.
            crate::coding_agent::session_resolve::session_storage_dir_for_open(
                &self.session_dir,
                &current_cwd_string(),
            ),
        )?;
        manager.ensure_exclusive_writer()?;
        // Upstream `assertSessionCwdExists` (session-cwd.ts:54-59): a stored
        // cwd that no longer exists is a hard error for the headless RPC host.
        if let Some(issue) = manager.missing_session_cwd() {
            return Err(anyhow::anyhow!(issue.error_message(&current_cwd_string())));
        }
        Ok(manager)
    }

    /// Construct the [`AgentSession`] via the factory, record it as the
    /// attached session, and return the attach/create payload.
    ///
    /// Subscribes the session-level event bridge (upstream rpc-mode.ts:351-
    /// 357 `session.subscribe((event) => output(toJsonEvent(event)))`): the
    /// events the agent-loop stream cannot carry (`queue_update`,
    /// `compaction_start`, `compaction_end`, `bash_execution_update`) are
    /// serialized by [`crate::coding_agent::json::to_session_event_json`] and
    /// streamed BARE on stdout like every other protocol line — including
    /// outside prompt runs (manual `compact`, idle steering, RPC `bash`).
    pub(super) fn build_and_attach(
        &self,
        session: Option<SessionManager>,
        out: &Out,
    ) -> Result<Option<(Value, Arc<AgentSession>)>, String> {
        // Replacing the session while a prompt run is in flight would let the
        // old run and the new session interleave frames on the same output.
        if self.run_in_flight() {
            return Err(
                "agent is streaming; wait for agent_settled before attach/create".to_owned(),
            );
        }
        // The session's own cwd (the one its storage was opened with) is the
        // directory its prompt templates and skills come from; capture it
        // before the manager is moved into the factory.
        let session_cwd = session.as_ref().map(|manager| manager.cwd().to_owned());
        let agent_session = (self.factory)(session).map_err(|error| error.to_string())?;
        // Session-event → stdout bridge: a bounded std channel (blocking send
        // = backpressure, mirroring the prompt event bridge) feeds a
        // forwarder thread that awaits the bounded stdout channel. The
        // bridge ends when the session is dropped or the writer dies.
        let (line_tx, line_rx) = std::sync::mpsc::sync_channel::<OutWire>(OUT_CHANNEL_CAPACITY);
        let forwarder_out = out.clone();
        std::thread::spawn(move || {
            for line in line_rx {
                if forwarder_out.tx.blocking_send(line).is_err() {
                    break;
                }
            }
        });
        // Keep the strong sender on the server state, NOT in the subscriber
        // closure: a detached background delivery can hold the session's
        // event list past teardown, and a strong sender there would keep this
        // forwarder (and its `Out` clone) alive forever.
        let line_tx = Arc::new(line_tx);
        *self
            .session_event_tx
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(Arc::clone(&line_tx));
        // ONE subscriber owns the RPC host's three session-event duties, so
        // the fan-out hands this handler the moved event instead of deep-
        // cloning it for two extra `All` watchers that only match
        // `AgentSettled`:
        //   1. release the prompt claim on the idle edge, BEFORE the
        //      `agent_settled` line is forwarded below. `agent_end` is
        //      emitted while the run is still settling; a client that reacts
        //      to it may send the next prompt immediately, and the claim must
        //      be free by the time the terminal session event reaches that
        //      client. The run-task guard remains the fallback for a run that
        //      fails before settling;
        //   2. forward the event to stdout;
        //   3. AFTER forwarding, check the host-level shutdown request
        //      (`ctx.shutdown`, upstream `shutdownHandler` +
        //      `checkShutdownRequested` at `agent_settled`, rpc-mode.ts:
        //      345-358): the session consumer recorded the request during the
        //      settling run, so wake the serve loop once the run is over. The
        //      request never aborts the run; the loop exits through the
        //      normal teardown.
        {
            let prompt_claim = Arc::clone(&self.prompt_claim);
            let weak_line_tx = Arc::downgrade(&line_tx);
            // `Weak`: this handler lives in the session's own subscriber
            // list, so a strong handle would be a reference cycle and keep
            // the session (and its event-forwarder thread, which holds an
            // `Out` clone) alive past teardown. The prompt task that emits
            // `agent_settled` holds the strong reference, so the upgrade
            // succeeds at the only moment the check matters.
            let shutdown_session = Arc::downgrade(&agent_session);
            let shutdown_signal = Arc::clone(&self.shutdown_signal);
            agent_session.on_session_event(Arc::new(move |event| {
                let settled = matches!(
                    &event,
                    crate::agent_session::SessionEvent::AgentSettled { .. }
                );
                if settled {
                    prompt_claim.store(false, Ordering::SeqCst);
                }
                if let Some(line_tx) = weak_line_tx.upgrade() {
                    let line = session_event_wire(&event);
                    if line_tx.send(line).is_err() {
                        // The forwarder is gone (writer died): drop further events.
                    }
                }
                if settled {
                    if let Some(session) = shutdown_session.upgrade() {
                        if take_session_shutdown_request(&session) {
                            shutdown_signal.notify_one();
                        }
                    }
                }
            }));
        }
        let state = agent_session.state();
        let data = json!({
            "id": state.session_id,
            "path": state.session_path,
            "model": state.model,
        });
        *self
            .session
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(Arc::clone(&agent_session));
        // Prompts run on a per-run thread/runtime (`spawn_prompt_run`), so a
        // `background: true` tool would be cancelled with it at settle. Bind
        // the RPC host's long-lived runtime — the one already serving the
        // inbox consumers — exactly like the SDK streaming path does.
        if let Ok(handle) = tokio::runtime::Handle::try_current() {
            agent_session.set_background_runtime(handle);
        }
        // Bind the command-discovery context to the session just built: the
        // cwd its storage carries, and the agent dir resolved NOW (the same
        // moment the factory resolved the session's configuration), so a
        // later agent-dir change cannot redirect `get_commands`.
        self.bind_resource_env(session_cwd.unwrap_or_else(current_cwd_string));
        Ok(Some((data, agent_session)))
    }

    /// Dispatch `session_start` at ATTACH, before the attach/create response
    /// (and so before any command the client sends next) reaches the wire.
    ///
    /// Upstream's RPC host awaits `session.bindExtensions` before its read
    /// loop (`rpc-mode.ts:338/397`), and `bindExtensions` emits the session's
    /// startup event (`agent-session.ts:3498`). pir deferred that event to the
    /// first prompt (`ensure_session_start` from the prompt path), so an
    /// extension that armed a timer, registered a tool, or called
    /// `ctx.shutdown()` from `session_start` did nothing until the client
    /// prompted — a sync shutdown there could never end an idle host
    /// (upstream #11599/#11746).
    ///
    /// Called AFTER `build_and_attach` installed the event bridge and
    /// published the session: an entry a handler appends, a status it queues,
    /// and the `ctx` facade it reads must all see the live session. The
    /// dispatch is once-guarded (`ensure_session_start`), so the prompt paths
    /// never re-emit.
    pub(super) async fn dispatch_attach_session_start(session: &AgentSession) {
        session.ensure_session_start().await;
    }

    pub(super) async fn handle_create(&self, value: &Value, out: &Out) -> CommandOutcome {
        let cwd = value
            .get("cwd")
            .and_then(Value::as_str)
            .map(str::to_owned)
            .unwrap_or_else(current_cwd_string);
        let session = SessionManager::create(&cwd, &self.session_dir)
            .map_err(|error| format!("cannot create session: {error}"))?;
        let outcome = self.build_and_attach(Some(session), out).map_err(|error| {
            if std::env::var_os("PIR_DEBUG_RPC").is_some() {
                eprintln!("[rpc-debug] create attach failed: {error}");
            }
            error
        })?;
        // NOTE: `session_start` is deliberately NOT awaited here. A handler
        // may `await ctx.ui.select()` (a dialog), and the client cannot reply
        // until it has seen this create response — awaiting the handler before
        // responding would deadlock. The CLI's startup session dispatches the
        // event before the read loop (see the startup `build_and_attach`), and
        // for an explicit `create`/`attach` command the once-guarded prompt
        // path dispatches it on the first prompt (the documented PIR behavior,
        // pinned by the rpc_extension_ui dialog tests).
        Ok(outcome.map(|(data, _)| data))
    }

    pub(super) async fn handle_attach(&self, value: &Value, out: &Out) -> CommandOutcome {
        let session = match value.get("session").and_then(Value::as_str) {
            Some(name) => self
                .resolve_session_file(name)
                .map_err(|error| error.to_string())?,
            None => SessionManager::continue_recent(&self.session_dir, &current_cwd_string())
                .map_err(|error| format!("cannot open recent session: {error}"))?,
        };
        let outcome = self.build_and_attach(Some(session), out)?;
        // See `handle_create`: a `session_start` handler that awaits a dialog
        // would deadlock if we awaited it before answering this command. The
        // startup-session path covers the upstream bind-at-startup case.
        Ok(outcome.map(|(data, _)| data))
    }

    pub(super) async fn handle_prompt(&self, value: &Value, out: &Out) -> Result<(), String> {
        if std::env::var_os("PIR_DEBUG_RPC").is_some() {
            eprintln!("[rpc-debug] prompt command");
        }
        let session = self.attached()?;
        // A storage replacement (`new_session`/`switch_session`/fork) aborts
        // and settles the run before swapping; a prompt landing in that
        // transaction must not start against the outgoing transcript.
        if self.storage_claim.load(Ordering::SeqCst) {
            return Err("a session switch is in progress; retry after it settles".to_owned());
        }
        let behavior = value
            .get("streamingBehavior")
            .filter(|behavior| !behavior.is_null());
        // `agent_end` is delivered from inside the agent loop, before the run
        // finishes persisting its remaining messages and releases the session
        // claim. A plain prompt sent immediately after that frame (the client
        // cannot see the settle window) must be admitted: wait for the run's
        // idle edge instead of rejecting with the streaming error. An explicit
        // `streamingBehavior` keeps its queue semantics.
        if behavior.is_none() && session.is_settling() {
            // A prompt submitted right after `agent_end` waits for the settle
            // window. Bounded for the same reason as `abort`: a wedged run
            // must not leave the request unanswered (the streaming gate
            // below still reports `busy` when the settle never completes).
            let _ = session.wait_until_idle_timeout(RPC_SETTLE_TIMEOUT).await;
            if self.storage_claim.load(Ordering::SeqCst) {
                return Err("a session switch is in progress; retry after it settles".to_owned());
            }
        }
        let mut text = message_text(value);
        if text.is_empty() {
            return Err("prompt requires a non-empty 'text' field".to_owned());
        }
        // `images` is part of the upstream prompt contract (`RpcCommand.prompt`,
        // rpc-types.ts:22): they ride the turn's user message. A phone child
        // additionally uses them for the inline image-token rewrite below.
        let images = prompt_images(value);
        let mut run = PromptRun::Text;
        if session.is_phone_child() {
            if !images.is_empty() {
                match phone_child::plan_inline_prompt(&text, &images, session.is_streaming()) {
                    // No token, no image, or no token/image pair.
                    InlinePromptAction::Unchanged => {}
                    InlinePromptAction::Transform {
                        text: flattened,
                        images,
                    } => {
                        // Busy or a slash command: flatten the token text and
                        // run the normal turn. The ordered images ride it when
                        // this is an idle slash command; while busy the native
                        // steering/follow-up queues are text-only (images on a
                        // queued message are a pre-existing protocol limit).
                        text = flattened;
                        if !session.is_streaming() {
                            run = PromptRun::WithImages(inline_image_blocks(&images));
                        }
                    }
                    // Idle: the reference `pi.sendMessage(..., {triggerTurn:
                    // true})` — persist the displayed custom message and let
                    // it start the run.
                    InlinePromptAction::Custom(message) => run = PromptRun::PhoneCustom(message),
                }
            }
        } else if !images.is_empty() {
            // Plain RPC prompt: the images join the user message exactly like
            // the interactive/print image path.
            run = PromptRun::WithImages(inline_image_blocks(&images));
        }
        // The extension `input` event runs for every user prompt, before the
        // streaming queue decision and before model/auth validation (upstream
        // `prompt()`); its source is `"rpc"`. A `handled` outcome CONSUMES the
        // prompt: acknowledge `disposition: "handled"` and start no turn (and
        // queue nothing). The transform then rides into the run through
        // `prompt_with_prepared_input`, so the event is never emitted twice.
        // A phone-child custom message is not a user prompt (`sendMessage`
        // with `triggerTurn`), so it bypasses the event like upstream.
        let (text, run) = match run {
            PromptRun::PhoneCustom(message) => (text, PromptRun::PhoneCustom(message)),
            run => {
                let input_images = match &run {
                    PromptRun::WithImages(images) => images.clone(),
                    _ => Vec::new(),
                };
                let streaming_behavior = if session.is_streaming() {
                    behavior.and_then(Value::as_str)
                } else {
                    None
                };
                match session
                    .prepare_prompt_input(&text, input_images, "rpc", streaming_behavior)
                    .await
                {
                    Some((text, images)) => {
                        let run = if images.is_empty() {
                            PromptRun::Text
                        } else {
                            PromptRun::WithImages(images)
                        };
                        (text, run)
                    }
                    None => {
                        let id = value.get("id").and_then(Value::as_str).map(str::to_owned);
                        out.response(
                            id.as_deref(),
                            "prompt",
                            Ok(Some(json!({ "disposition": "handled" }))),
                        )
                        .await?;
                        return Ok(());
                    }
                }
            }
        };
        if std::env::var_os("PIR_DEBUG_RPC").is_some() {
            eprintln!(
                "[rpc-debug] prepared streaming={} claim={}",
                session.is_streaming(),
                self.prompt_claim.load(Ordering::SeqCst)
            );
        }
        if session.is_streaming() {
            // Upstream agent-session.ts:2012-2022: a prompt arriving while
            // the agent streams REQUIRES an explicit `streamingBehavior` —
            // without one the prompt is rejected ("Agent is already
            // processing. …"), never silently steered. `"followUp"` routes
            // into the follow-up queue, every other truthy value steers
            // (upstream's `if (=== "followUp") … else steer`); both answer
            // disposition "queued", and both keep the images the prompt
            // carried (upstream queues `processedInput.images`).
            let Some(behavior) = behavior else {
                return Err(
                    "Agent is already processing. Specify streamingBehavior ('steer' or \
                     'followUp') to queue the message."
                        .to_owned(),
                );
            };
            let disposition = if behavior.as_str() == Some("followUp") {
                match run {
                    PromptRun::WithImages(images) => {
                        session.follow_up_message(crate::agent_session::user_message(&text, images))
                    }
                    _ => {
                        session.follow_up(&text);
                        crate::agent_session::Disposition::Queued
                    }
                }
            } else {
                match run {
                    PromptRun::WithImages(images) => {
                        session.steer_message(crate::agent_session::user_message(&text, images))
                    }
                    _ => {
                        session.steer(&text);
                        crate::agent_session::Disposition::Queued
                    }
                }
            };
            let id = value.get("id").and_then(Value::as_str).map(str::to_owned);
            return out
                .response(
                    id.as_deref(),
                    "prompt",
                    Ok(Some(json!({ "disposition": disposition }))),
                )
                .await;
        }
        // A MANUAL compaction is NOT a streaming run (`is_streaming()` is
        // false) but it owns the transcript. This branch must run BEFORE the
        // prompt claim/ack: without it the frame was answered
        // `disposition: "started"` and the spawned run then failed
        // asynchronously with "Cannot submit a prompt while compaction is in
        // progress" — an acknowledged prompt that silently never ran.
        //
        // With an explicit `streamingBehavior` the message is ordinary queued
        // input: steering/follow-up survives the compaction and is delivered
        // exactly once by the next run. Without one, reject synchronously.
        //
        // Same contract as the streaming branch above: answer `queued`, and
        // keep the images the prompt carried.
        if session.is_compacting() {
            let Some(behavior) = behavior else {
                return Err("Cannot submit a prompt while compaction is in progress. \
                            Wait for compaction to finish and retry."
                    .to_owned());
            };
            let disposition = if behavior.as_str() == Some("followUp") {
                match run {
                    PromptRun::WithImages(images) => {
                        session.follow_up_message(crate::agent_session::user_message(&text, images))
                    }
                    _ => {
                        session.follow_up(&text);
                        crate::agent_session::Disposition::Queued
                    }
                }
            } else {
                match run {
                    PromptRun::WithImages(images) => {
                        session.steer_message(crate::agent_session::user_message(&text, images))
                    }
                    _ => {
                        session.steer(&text);
                        crate::agent_session::Disposition::Queued
                    }
                }
            };
            let id = value.get("id").and_then(Value::as_str).map(str::to_owned);
            return out
                .response(
                    id.as_deref(),
                    "prompt",
                    Ok(Some(json!({ "disposition": disposition }))),
                )
                .await;
        }
        // Reserve the streaming claim synchronously, before responding
        // (upstream checks `isStreaming` in its prompt preflight): two rapid
        // prompts can never both be acknowledged — the second gets an error
        // response instead of failing silently inside the spawned task.
        if self.prompt_claim.swap(true, Ordering::SeqCst) {
            return Err("agent is streaming; queue the message with steer instead".to_owned());
        }
        // Admit the run into the SESSION before acknowledging it. The session
        // CAS is the atomic point that excludes a manual compaction: a
        // compaction that wins the session between the preflight above and
        // this claim makes `try_claim_run` fail here, so the client gets the
        // honest busy error synchronously instead of an acknowledged
        // `started` prompt whose spawned run is rejected. The admission guard
        // releases the session claim if this handler exits without starting
        // the run (ack writer failure), and the spawned run adopts it.
        let disposition = session.input_disposition();
        let admission = match session.try_claim_run() {
            Ok(admission) => admission,
            Err(error) => {
                self.prompt_claim.store(false, Ordering::SeqCst);
                return Err(error.to_string());
            }
        };
        // The RAII claim guard is built HERE, before anything that can fail or
        // never be polled: moving it into the spawned run alone left the claim
        // taken forever when the response could not be queued (writer gone) or
        // the run's thread/runtime failed to start (the future is dropped
        // without ever being polled, so a guard built inside it never exists).
        let claim_guard = PromptClaimGuard(Arc::clone(&self.prompt_claim));
        // Acknowledge acceptance first so the response line precedes all
        // events emitted by the run; the disposition reports what happened to
        // the input (upstream `PromptDisposition`). Captured before the
        // admission above (which already marks the session RUNNING), so an
        // accepted prompt keeps reporting `started`.
        let id = value.get("id").and_then(Value::as_str).map(str::to_owned);
        out.response(
            id.as_deref(),
            "prompt",
            Ok(Some(json!({ "disposition": disposition }))),
        )
        .await?;

        // Event bridge: the agent loop calls the handler synchronously, so a
        // bounded std channel (blocking send = backpressure on the loop,
        // mirroring upstream's awaited writes) feeds a forwarder thread that
        // awaits the bounded stdout channel. A dead writer ends the bridge;
        // the run then reports a terminal error line instead of streaming
        // into a closed pipe.
        let (line_tx, line_rx) = std::sync::mpsc::sync_channel::<OutWire>(OUT_CHANNEL_CAPACITY);
        let degraded = Arc::new(AtomicBool::new(false));
        let forwarder_out = out.clone();
        let forwarder_degraded = Arc::clone(&degraded);
        std::thread::spawn(move || {
            for line in line_rx {
                if forwarder_out.tx.blocking_send(line).is_err() {
                    forwarder_degraded.store(true, Ordering::SeqCst);
                    break;
                }
            }
        });
        let events: crate::agent_session::EventHandler = {
            let degraded = Arc::clone(&degraded);
            Arc::new(move |event| {
                // Upstream streams each session event BARE at top level, one
                // per line (rpc-mode.ts `output(toJsonEvent(event))`) through
                // the shared event serializer: `message_update` lines carry
                // the hoisted `usage` and the partial-stripped
                // `assistantMessageEvent` and NO cumulative `message`
                // snapshot (modes/json-event.ts), exactly like the JSON print
                // mode. The line is rendered straight from the borrowed event
                // and pinned byte-identical to the `Value` construction
                // (`PIR-BIN-099`).
                let line = agent_event_wire(&event);
                // Blocking send on the bounded bridge = backpressure. A
                // disconnected forwarder (dead writer) is recorded instead of
                // blocking the loop forever.
                if line_tx.send(line).is_err() {
                    degraded.store(true, Ordering::SeqCst);
                }
            })
        };
        let task_out = out.clone();
        let task_id = id.clone();
        if std::env::var_os("PIR_DEBUG_RPC").is_some() {
            eprintln!("[rpc-debug] spawning prompt run");
        }
        // The prompt future runs on a per-run runtime (`spawn_prompt_run`).
        // Pin the inbox consumers to THIS long-lived serving runtime first:
        // a consumer lazily spawned inside the per-run runtime dies with it,
        // so steering/follow-up queued during a later turn would sit in the
        // channel forever (A27 P1: warm steer/followUp accepted but never
        // delivered, pendingMessageCount stuck at 1).
        if let Ok(queue_runtime) = tokio::runtime::Handle::try_current() {
            session.ensure_queue_consumers_on(&queue_runtime);
        }
        // A dedicated thread/runtime, not `tokio::spawn`: the run's event
        // bridge blocks when the client's stdout stalls, and that must never
        // park the serving runtime's only worker (see `spawn_prompt_run`).
        //
        // Spawn failure answers the already-acknowledged prompt with an error
        // frame: the client was told `started`, so it is waiting for the
        // run's terminal event, and a silently dropped future would leave it
        // waiting forever.
        let failure_out = out.clone();
        let failure_id = id.clone();
        spawn_prompt_run(
            async move {
                // RAII claim guard: released exactly where the run settles —
                // and also on a panic or task cancellation, which the former
                // post-await `store(false)` missed, permanently wedging every
                // later prompt behind "agent is streaming". Constructed
                // outside this future (see above), so a future that is never
                // polled still releases the claim.
                let _claim_guard = claim_guard;
                if std::env::var_os("PIR_DEBUG_RPC").is_some() {
                    eprintln!("[rpc-debug] prompt future started");
                }
                let result = {
                    match run {
                        // The `input` event was already dispatched by
                        // `prepare_prompt_input` above (source "rpc"); the run
                        // consumes that transform instead of emitting again.
                        PromptRun::Text => {
                            session
                                .prompt_with_prepared_input_admitted(
                                    &text,
                                    Vec::new(),
                                    events,
                                    admission,
                                )
                                .await
                        }
                        // Idle slash command with inline image tokens: the
                        // flattened text plus the ordered images.
                        PromptRun::WithImages(images) => {
                            session
                                .prompt_with_prepared_input_admitted(
                                    &text, images, events, admission,
                                )
                                .await
                        }
                        // Idle inline image prompt: the displayed custom
                        // message starts the turn (`pi.sendMessage(...,
                        // {triggerTurn: true})`); the interleaved content is
                        // persisted as-is.
                        PromptRun::PhoneCustom(message) => {
                            session
                                .run_custom_turn_admitted(message, events, admission)
                                .await
                        }
                    }
                };
                if degraded.load(Ordering::SeqCst) {
                    eprintln!("pir rpc: prompt event stream ended: output writer closed");
                    // Best-effort terminal error line for the interrupted run.
                    let _ = task_out
                        .response(
                            task_id.as_deref(),
                            "prompt",
                            Err("rpc output writer closed mid-run; the event stream ended"
                                .to_owned()),
                        )
                        .await;
                }
                if let Err(error) = result {
                    eprintln!("pir rpc: prompt failed: {error}");
                    // The claim was taken but the run never started (an
                    // external stream raced in): report the failure as a
                    // response frame instead of swallowing it.
                    let _ = task_out
                        .response(task_id.as_deref(), "prompt", Err(error.to_string()))
                        .await;
                }
            },
            move || {
                // The acceptance frame is on the wire, so the client is
                // waiting for this prompt's terminal event. Answer it with an
                // error frame instead of leaving the request open. This runs
                // either inside the serving runtime (thread-spawn failure) or
                // on the new thread (runtime-build failure), so it uses the
                // non-blocking write: `blocking_send` would panic in the
                // first case and there is nothing to wait for at teardown.
                let _ = failure_out.try_response(
                    failure_id.as_deref(),
                    "prompt",
                    Err("the rpc agent task could not start".to_owned()),
                );
            },
        );
        Ok(())
    }

    pub(super) async fn handle_compact(&self, value: &Value) -> CommandOutcome {
        let session = self.attached()?;
        // A manual compaction summarizes the WHOLE transcript; a paged
        // session widens first instead of compacting its tail window.
        ensure_full_session(&session).await?;
        let instructions = value
            .get("customInstructions")
            .and_then(Value::as_str)
            .map(str::to_owned);
        let (result, estimated_tokens_after) = session
            .compact_with_estimated_tokens(instructions.as_deref())
            .await
            .map_err(|error| error.to_string())?;
        // The full upstream `CompactionResult` (rpc-types.ts:185,
        // compaction.ts:105-114): `usage` is the summarizer response's usage
        // and `details` the persisted `CompactionDetails` file lists, exactly
        // as the `compaction_end` session event carries them. `firstKeptIndex`
        // stays as the pir-only addition (a client that resolves entry ids
        // through `get_entries` can also use the upstream `firstKeptEntryId`).
        //
        // Limitation: when a `session_before_compact` handler REPLACES the
        // compaction, its arbitrary `details` payload is reduced to the
        // `readFiles`/`modifiedFiles` lists at parse time
        // (`parse_extension_compaction`); pir's `CompactionResult` has no slot
        // for other extension data, so that part is not echoed back.
        let mut data =
            crate::agent_session::compaction_result_wire(&result, estimated_tokens_after);
        if let Some(object) = data.as_object_mut() {
            object.insert("firstKeptIndex".to_owned(), json!(result.first_kept_index));
        }
        Ok(Some(data))
    }

    // -------------------------------------------------------------------
    // Session-control commands (upstream rpc-mode.ts)
    // -------------------------------------------------------------------

    pub(super) fn serialize_model(model: &pir_ai_types::Model) -> Value {
        serde_json::to_value(model).unwrap_or_else(|_| json!(model.id))
    }

    /// Reload extensions, skills, prompts and themes (`AgentSession::reload`,
    /// the CLI `/reload` equivalent). A run in flight is refused by `reload`
    /// itself; the error names that condition.
    pub(super) async fn handle_reload(&self) -> CommandOutcome {
        let session = self.attached()?;
        let outcome = session.reload().await.map_err(|error| error.to_string())?;
        Ok(Some(json!({
            "extensionsReloaded": outcome.extensions_reloaded,
            "nativePluginsReloaded": outcome.native_plugins_reloaded,
        })))
    }

    pub(super) async fn handle_clear_queue(&self) -> CommandOutcome {
        let session = self.attached()?;
        let cleared = session.clear_queue().await;
        Ok(Some(
            serde_json::to_value(cleared).map_err(|error| error.to_string())?,
        ))
    }

    pub(super) async fn handle_get_state(&self) -> CommandOutcome {
        let session = self.attached()?;
        // `messageCount` is a whole-session number; a paged session widens
        // (once — later calls are no-ops) so the client's count is complete.
        ensure_full_session(&session).await?;
        let snapshot = session.state();
        let state = json!({
            "model": Self::serialize_model(&session.model()),
            "thinkingLevel": session.thinking_level(),
            "isStreaming": snapshot.streaming,
            // Upstream reports `session.isCompacting` (rpc-mode.ts:453); pir's
            // facade flags every compaction run (manual/threshold/overflow).
            "isCompacting": session.is_compacting(),
            "steeringMode": session.steering_mode(),
            "followUpMode": session.follow_up_mode(),
            "sessionFile": snapshot.session_path,
            "sessionId": snapshot.session_id,
            "sessionName": session.session_name().await,
            "autoCompactionEnabled": session.auto_compaction_enabled(),
            "messageCount": session.message_count().await,
            "pendingMessageCount": session.pending_message_count(),
            // PIR-BIN-075: a store-less (--no-session / SDK without a store)
            // session bounds its in-memory transcript and drops the OLDEST
            // messages at that cap. `historyTrimmed` tells a client the
            // transcript is not the whole conversation and
            // `historyDroppedMessages` how much is missing. Both are `false`/
            // `0` on a persisted session (the cap never applies there), so
            // the pre-fix wire shape is unchanged for those.
            "historyTrimmed": snapshot.history_trimmed,
            "historyDroppedMessages": snapshot.history_dropped_messages,
        });
        Ok(Some(state))
    }

    pub(super) async fn handle_set_model(&self, value: &Value) -> CommandOutcome {
        let session = self.attached()?;
        let provider = value.get("provider").and_then(Value::as_str).unwrap_or("");
        let model_id = value.get("modelId").and_then(Value::as_str).unwrap_or("");
        let model = session
            .find_model(provider, model_id)
            .ok_or_else(|| format!("Model not found: {provider}/{model_id}"))?;
        session
            .set_model(model.clone())
            .await
            .map_err(|error| error.to_string())?;
        Ok(Some(Self::serialize_model(&model)))
    }

    pub(super) async fn handle_cycle_model(&self) -> CommandOutcome {
        let session = self.attached()?;
        match session
            .cycle_model()
            .await
            .map_err(|error| error.to_string())?
        {
            Some(cycle) => Ok(Some(
                serde_json::to_value(cycle).map_err(|error| error.to_string())?,
            )),
            None => Ok(Some(Value::Null)),
        }
    }

    pub(super) fn handle_available_models(&self) -> CommandOutcome {
        let session = self.attached()?;
        let models: Vec<Value> = session
            .available_models()
            .iter()
            .map(Self::serialize_model)
            .collect();
        Ok(Some(json!({ "models": models })))
    }

    pub(super) async fn handle_set_thinking_level(&self, value: &Value) -> CommandOutcome {
        let session = self.attached()?;
        let level_text = value.get("level").and_then(Value::as_str).unwrap_or("");
        let level = crate::ai::providers::resolution::parse_thinking_level(level_text)
            .ok_or_else(|| format!("Invalid thinking level: {level_text}"))?;
        let applied = session.set_thinking_level(level).await;
        // Upstream answers with bare success (rpc-mode.ts:497-500); the
        // applied level is visible via get_state.
        let _ = applied;
        Ok(None)
    }

    pub(super) async fn handle_cycle_thinking_level(&self) -> CommandOutcome {
        let session = self.attached()?;
        match session.cycle_thinking_level().await {
            Some(level) => Ok(Some(json!({ "level": level }))),
            None => Ok(Some(Value::Null)),
        }
    }

    pub(super) fn handle_available_thinking_levels(&self) -> CommandOutcome {
        let session = self.attached()?;
        Ok(Some(
            json!({ "levels": session.available_thinking_levels() }),
        ))
    }

    pub(super) fn handle_set_steering_mode(&self, value: &Value) -> CommandOutcome {
        let session = self.attached()?;
        session.set_steering_mode(parse_queue_mode(value)?);
        Ok(None)
    }

    pub(super) fn handle_set_follow_up_mode(&self, value: &Value) -> CommandOutcome {
        let session = self.attached()?;
        session.set_follow_up_mode(parse_queue_mode(value)?);
        Ok(None)
    }

    pub(super) fn handle_set_auto_compaction(&self, value: &Value) -> CommandOutcome {
        let session = self.attached()?;
        let enabled = value
            .get("enabled")
            .and_then(Value::as_bool)
            .ok_or("set_auto_compaction requires a boolean 'enabled' field")?;
        session.set_auto_compaction_enabled(enabled);
        Ok(None)
    }

    pub(super) fn handle_set_auto_retry(&self, value: &Value) -> CommandOutcome {
        let session = self.attached()?;
        let enabled = value
            .get("enabled")
            .and_then(Value::as_bool)
            .ok_or("set_auto_retry requires a boolean 'enabled' field")?;
        session.set_auto_retry_enabled(enabled);
        Ok(None)
    }

    pub(super) fn handle_abort_retry(&self) -> CommandOutcome {
        self.attached()?.abort_retry();
        Ok(None)
    }

    pub(super) async fn handle_bash(&self, value: &Value) -> CommandOutcome {
        let session = self.attached()?;
        let command = value
            .get("command")
            .and_then(Value::as_str)
            .ok_or("bash requires a 'command' field")?;
        let exclude_from_context = value
            .get("excludeFromContext")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        // Extension hook first (upstream `emitUserBash`): handlers on BOTH
        // plugin faces are consulted exactly once — the JS runtime at its
        // host-list slot and every native Rust plugin — and a handler that
        // executed the command short-circuits the local execution; its result
        // becomes the response and is recorded explicitly (upstream
        // rpc-mode.ts:569-573 `recordBashResult`). With neither face
        // configured the wrapper reports `Local` and the command runs below.
        let generation = session.session_storage_generation();
        let outcome = session
            .dispatch_user_bash_event(command, exclude_from_context)
            .await;
        match outcome {
            crate::agent_session::UserBashOutcome::Handled {
                output,
                exit_code,
                cancelled,
                truncated,
                full_output_path,
                full_output_error,
            } => {
                // The handler's own `BashResult`, echoed unchanged (upstream
                // `success(id, "bash", eventResult.result)`, rpc-mode.ts:577-586)
                // and recorded verbatim, so its exit code and spill path reach
                // both the client and the model's transcript (PIR-BIN-137).
                let result = crate::agent_session::BashResult {
                    output,
                    exit_code: exit_code.map(|code| code as i32),
                    cancelled,
                    truncated,
                    full_output_path,
                    full_output_error,
                };
                session
                    .record_extension_bash_result_at_generation(
                        command,
                        &result,
                        exclude_from_context,
                        generation,
                    )
                    .await;
                // The handler's whole `BashResult`, and nothing else: upstream
                // answers `success(id, "bash", eventResult.result)` verbatim
                // (rpc-mode.ts:577-586), so an extra `isError` key would be a
                // field upstream never sends (PIR-BIN-137 re-check).
                return Ok(Some(
                    serde_json::to_value(&result).map_err(|error| error.to_string())?,
                ));
            }
            crate::agent_session::UserBashOutcome::Operations { operations } => {
                // Upstream rpc-mode.ts:579-583 passes
                // `operations: eventResult?.operations` into `executeBash`,
                // whose local default is replaced by the extension's
                // `BashOperations.exec` (a JS closure over its own
                // transport). The session's executor runs those operations
                // through the extension runtime — streaming the same
                // `bash_execution_update` session events as a local command —
                // and RECORDS the result itself, so the response is its
                // `BashResult` and the result is not recorded twice here.
                let result = session
                    .execute_user_bash_operations(
                        &operations,
                        command,
                        exclude_from_context,
                        None,
                        generation,
                    )
                    .await;
                return Ok(Some(
                    serde_json::to_value(&result).map_err(|error| error.to_string())?,
                ));
            }
            crate::agent_session::UserBashOutcome::Aborted { errors } => {
                // Upstream reports every handler failure through the
                // extension runtime's `onError` as its own frame
                // (`rpc-mode.ts:370-372`), and the `bash` request is refused
                // with the handler's message -- a generic sentence left the
                // client with no idea what the extension said (PIR-BIN-138).
                self.emit_extension_errors(&errors).await;
                let message = errors
                    .last()
                    .map(|error| error.error.clone())
                    .unwrap_or_else(|| "bash command aborted by an extension handler".to_owned());
                return Err(message);
            }
            crate::agent_session::UserBashOutcome::Local => {}
        }
        // Upstream rpc-mode.ts:577-586 passes the RPC request id as
        // `executeBash`'s `options.id`, so every streamed chunk emits
        // `{type: "bash_execution_update", id, delta}` on the event stream
        // (agent-session.ts:3862); pir forwards those through the
        // session-event bridge (see `build_and_attach`).
        let id = value.get("id").and_then(Value::as_str);
        let result = session
            .execute_bash_with_id_at_generation(command, exclude_from_context, id, None, generation)
            .await;
        Ok(Some(
            serde_json::to_value(result).map_err(|error| error.to_string())?,
        ))
    }

    pub(super) fn handle_abort_bash(&self) -> CommandOutcome {
        self.attached()?.abort_bash();
        Ok(None)
    }

    /// In-flight background tool calls of the attached session
    /// (`TOOL-BACKGROUND-SCOPE.md` §2.5).
    ///
    /// Payload: one JSON array of `{callId, toolName, parentToolCallId?}`
    /// snapshots — an empty array when nothing is in flight. The key names
    /// are the ones the `background_tool_end` event uses, so a client can
    /// correlate a snapshot with the completion it later receives;
    /// `parentToolCallId` is omitted for model-issued calls (the
    /// `Option::is_none` omission style of the sibling event payloads).
    /// `BackgroundCallStatus` carries no `rename_all` of its own (and is
    /// owned by another module), so the wire keys are mapped explicitly here
    /// instead of serializing it wholesale.
    pub(super) fn handle_background_calls(&self) -> CommandOutcome {
        let calls: Vec<Value> = self
            .attached()?
            .background_calls()
            .into_iter()
            .map(|call| {
                let mut entry = json!({ "callId": call.call_id, "toolName": call.tool_name });
                if let Some(parent) = call.parent_call_id {
                    entry["parentToolCallId"] = json!(parent);
                }
                entry
            })
            .collect();
        Ok(Some(Value::Array(calls)))
    }

    /// Abort one in-flight background tool call by its provider tool-call id
    /// (the `abort_bash` mirror, per call id).
    ///
    /// Payload: `{"inFlight": bool}` — `true` when the call was still in
    /// flight and its own abort signal has now been fired, `false` for an
    /// unknown or already settled id (a successful no-op). Unlike
    /// `abort_bash`'s bare success, the boolean tells the client whether the
    /// abort actually cancelled anything.
    pub(super) fn handle_abort_background(&self, value: &Value) -> CommandOutcome {
        let session = self.attached()?;
        let call_id = value
            .get("callId")
            .and_then(Value::as_str)
            .ok_or("abort_background requires a 'callId' field")?;
        Ok(Some(
            json!({ "inFlight": session.abort_background(call_id) }),
        ))
    }

    /// Abort every in-flight background tool call of the attached session
    /// (the session-switch / teardown path of `TOOL-BACKGROUND-SCOPE.md`
    /// §2.5).
    ///
    /// Payload: the number of calls that were cancelled (`0` when none was in
    /// flight).
    pub(super) fn handle_abort_all_background(&self) -> CommandOutcome {
        Ok(Some(json!(self.attached()?.abort_all_background())))
    }

    pub(super) async fn handle_session_stats(&self) -> CommandOutcome {
        let session = self.attached()?;
        // Token/cost/message totals cover the whole session (including
        // history compaction removed); widening first keeps a paged session
        // from reporting only its tail window.
        ensure_full_session(&session).await?;
        let stats = session.session_stats().await;
        Ok(Some(
            serde_json::to_value(stats).map_err(|error| error.to_string())?,
        ))
    }

    #[cfg(feature = "export-html")]
    pub(super) async fn handle_export_html(&self, value: &Value) -> CommandOutcome {
        let session = self.attached()?;
        let Some(path) = session.state().session_path else {
            return Err("cannot export an in-memory session (--no-session)".to_owned());
        };
        let output = value
            .get("outputPath")
            .and_then(Value::as_str)
            .map(std::path::PathBuf::from);
        let written = crate::coding_agent::export_html::export_session_to_html(
            std::path::Path::new(&path),
            output.as_deref(),
        )
        .map_err(|error| error.to_string())?;
        Ok(Some(json!({ "path": written.display().to_string() })))
    }

    /// `export_html` without the `export-html` feature (an `rpc`-only library
    /// build): the command stays on the wire and answers the documented
    /// missing-feature error. The error is returned BEFORE `attached()`, so
    /// the text is pinnable without a session/provider and an unattached
    /// client gets the same answer as an attached one.
    #[cfg(not(feature = "export-html"))]
    pub(super) async fn handle_export_html(&self, _value: &Value) -> CommandOutcome {
        Err(
            "`export_html` is unavailable: this build was built without the `export-html` feature"
                .to_owned(),
        )
    }

    pub(super) async fn handle_new_session(&self, value: &Value) -> CommandOutcome {
        let session = self.attached()?;
        if session.session_manager().is_none() {
            return Err("no attached session storage; the run stays ephemeral".to_owned());
        }
        let _swap = self.begin_storage_replacement()?;
        let cwd = session
            .with_session_manager(|sm| sm.cwd().to_owned())
            .await
            .unwrap_or_else(current_cwd_string);
        let mut new_session = SessionManager::create(&cwd, &self.session_dir)
            .map_err(|error| format!("new session failed: {error}"))?;
        // Optional `parentSession` (upstream `newSession({ parentSession })`):
        // re-issue the fresh header with the parent link recorded. The API is
        // always available on the attached session, so the field is honored.
        if let Some(parent) = value
            .get("parentSession")
            .and_then(Value::as_str)
            .map(str::to_owned)
        {
            new_session
                .new_session(Some(crate::session_manager::NewSessionOptions {
                    id: None,
                    parent_session: Some(parent),
                }))
                .map_err(|error| format!("new session failed: {error}"))?;
        }
        // Upstream `teardownCurrent`: abort and settle an in-flight run before
        // the outgoing transcript is replaced, so its aborted turn (assistant
        // message included) is persisted there and the old agent can never
        // emit into the replacement session.
        self.settle_before_storage_replacement(&session).await?;
        if !session.replace_session_storage(new_session).await {
            // Only a `session_before_switch` handler can refuse here (storage
            // was checked above): upstream answers `{cancelled: true}`.
            return Ok(Some(json!({ "cancelled": true })));
        }
        // The session now lives in a fresh file for `cwd`: commands are
        // discovered from that cwd from here on.
        self.rebind_resource_cwd(cwd);
        Ok(Some(json!({ "cancelled": false })))
    }

    pub(super) async fn handle_switch_session(&self, value: &Value) -> CommandOutcome {
        let session = self.attached()?;
        let name = value
            .get("sessionPath")
            .and_then(Value::as_str)
            .ok_or("switch_session requires a 'sessionPath' field")?;
        if session.session_manager().is_none() {
            return Err("no attached session storage; the run stays ephemeral".to_owned());
        }
        let _swap = self.begin_storage_replacement()?;
        let manager = self
            .resolve_session_file(name)
            .map_err(|error| error.to_string())?;
        let switched_cwd = manager.cwd().to_owned();
        self.settle_before_storage_replacement(&session).await?;
        if !session.replace_session_storage(manager).await {
            return Ok(Some(json!({ "cancelled": true })));
        }
        // The swapped-in session carries its own cwd; `get_commands` follows
        // it.
        self.rebind_resource_cwd(switched_cwd);
        // Upstream `switchSession` answers with `{cancelled}` only.
        Ok(Some(json!({ "cancelled": false })))
    }

    pub(super) async fn handle_fork(&self, value: &Value) -> CommandOutcome {
        // Upstream rpc-mode.ts:577-586: `runtimeHost.fork(command.entryId)`
        // → `fork(entryId, undefined)` → position defaults to "before"
        // (agent-session-runtime.ts:263-289): the entry must be a user
        // message, the fork branches at its PARENT (a fresh session with a
        // `parentSession` link when there is none), and the response carries
        // `text: result.selectedText` / `cancelled`. pir additionally accepts
        // `position` ("at" branches at the entry itself) for the
        // `runtimeHost.fork(entryId, {position})` surface. Upstream's
        // `session_before_fork` dispatch (a cancel aborts the fork) runs
        // inside `AgentSession::fork_entry`.
        let session = self.attached()?;
        match value.get("entryId").and_then(Value::as_str) {
            Some(entry_id) => {
                let _swap = self.begin_storage_replacement()?;
                self.settle_before_storage_replacement(&session).await?;
                let position = crate::agent_session::ForkPosition::parse(
                    value.get("position").and_then(Value::as_str),
                );
                match session.fork_entry(entry_id, position).await {
                    Ok(crate::agent_session::ForkEntryOutcome::Branched { selected_text }) => {
                        let mut data = json!({ "cancelled": false });
                        if let Some(text) = selected_text {
                            data["text"] = json!(text);
                        }
                        Ok(Some(data))
                    }
                    Ok(crate::agent_session::ForkEntryOutcome::Cancelled) => {
                        Ok(Some(json!({ "cancelled": true })))
                    }
                    Err(error) => Err(error),
                }
            }
            None => {
                let cancelled = self.fork_current("fork").await?;
                Ok(Some(json!({ "text": "", "cancelled": cancelled })))
            }
        }
    }

    pub(super) async fn handle_clone(&self) -> CommandOutcome {
        let cancelled = self.fork_current("clone").await?;
        // Upstream `clone` answers with `{cancelled}` only.
        Ok(Some(json!({ "cancelled": cancelled })))
    }

    /// Shared `fork`/`clone` body (upstream forks from a selected entry; pir
    /// duplicates the session at the current position). Returns whether a
    /// `session_before_switch` handler cancelled the storage replacement.
    pub(super) async fn fork_current(&self, label: &str) -> Result<bool, String> {
        let session = self.attached()?;
        let Some(path) = session.state().session_path else {
            return Err(format!(
                "cannot {label} an in-memory session (--no-session)"
            ));
        };
        if session.session_manager().is_none() {
            return Err("no attached session storage; the run stays ephemeral".to_owned());
        }
        let _swap = self.begin_storage_replacement()?;
        let cwd = session
            .with_session_manager(|sm| sm.cwd().to_owned())
            .await
            .unwrap_or_else(current_cwd_string);
        let forked = SessionManager::fork_from_source(
            std::path::Path::new(&path),
            &cwd,
            &self.session_dir,
            None,
        )
        .map_err(|error| format!("{label} failed: {error}"))?;
        self.settle_before_storage_replacement(&session).await?;
        if !session.replace_session_storage_forked(forked).await {
            return Ok(true);
        }
        // The forked storage keeps this cwd; command discovery follows it.
        self.rebind_resource_cwd(cwd);
        Ok(false)
    }

    pub(super) async fn handle_get_entries(&self, value: &Value) -> CommandOutcome {
        let session = self.attached()?;
        // Whole-session read: a paged session widens first, so `since` can
        // name an entry in the skipped prefix and the client never receives a
        // truncated entry list.
        ensure_full_session(&session).await?;
        let Some(handle) = session.session_manager() else {
            return Err("no attached session storage".to_owned());
        };
        let manager = handle.lock().await;
        // Serialize straight off the resident (Arc-shared) list: `entries()`
        // deep-clones every entry (tool outputs included) just to hand the
        // clone to `to_value`, which this command — polled by clients with
        // `since` — paid per call. The header filter and the JSON bytes are
        // the same (r2b per-worker row R6).
        // Resolve `since` on the entry metadata BEFORE serializing: with a cursor,
        // only the entries after it are needed. Then move the serialized
        // values into the response map (a `json!` wrapper deep-clones the
        // whole Vec<Value>).
        let resident: Vec<_> = manager
            .resident_entries()
            .iter()
            .filter(|entry| !entry.is_header())
            .collect();
        let skip = if let Some(since) = value.get("since").and_then(Value::as_str) {
            let index = resident
                .iter()
                .position(|entry| entry.id() == Some(since))
                .ok_or_else(|| format!("Entry not found: {since}"))?;
            index + 1
        } else {
            0
        };
        let entries: Vec<Value> = resident
            .into_iter()
            .skip(skip)
            .filter_map(|entry| serde_json::to_value(&**entry).ok())
            .collect();
        let leaf = manager.leaf_id().map(str::to_owned);
        let mut data = serde_json::Map::new();
        data.insert(String::from("entries"), Value::Array(entries));
        data.insert(
            String::from("leafId"),
            leaf.map_or(Value::Null, Value::String),
        );
        Ok(Some(Value::Object(data)))
    }

    pub(super) async fn handle_get_tree(&self) -> CommandOutcome {
        let session = self.attached()?;
        // Whole-session read (see `ensure_full_session`): the tree the client
        // walks must cover the prefix, and a later tree navigation/entry read
        // resolves ids through the resident index.
        ensure_full_session(&session).await?;
        let Some(handle) = session.session_manager() else {
            return Err("no attached session storage".to_owned());
        };
        let manager = handle.lock().await;
        // Iterative serialization: the tree nests one node per entry, and the
        // recursive `serde` path would overflow on a long session (see
        // `tree_to_value`). The response object is built with explicit inserts
        // because `json!` routes a `Value` expression through
        // `serde_json::to_value`, i.e. a recursive deep clone of the tree; the
        // writer task serializes and tears the value down iteratively.
        let tree = tree_to_value(manager.tree());
        let leaf = manager.leaf_id().map(str::to_owned);
        let mut data = serde_json::Map::new();
        data.insert(String::from("tree"), tree);
        data.insert(
            String::from("leafId"),
            leaf.map_or(Value::Null, Value::String),
        );
        Ok(Some(Value::Object(data)))
    }

    pub(super) async fn handle_last_assistant_text(&self) -> CommandOutcome {
        let session = self.attached()?;
        // Reads the transcript: widen a paged session first (a tail window
        // whose newest entry is not an assistant message would answer `null`
        // for a session that HAS one in the prefix).
        ensure_full_session(&session).await?;
        let text = session.last_assistant_text().await;
        Ok(Some(json!({ "text": text })))
    }

    pub(super) async fn handle_set_session_name(&self, value: &Value) -> CommandOutcome {
        let session = self.attached()?;
        let name = value
            .get("name")
            .and_then(Value::as_str)
            .unwrap_or("")
            .trim()
            .to_owned();
        if name.is_empty() {
            return Err("Session name cannot be empty".to_owned());
        }
        session
            .set_session_name(&name)
            .await
            .map_err(|error| error.to_string())?;
        Ok(None)
    }

    /// Upstream `get_messages` (`{ messages: session.messages }`).
    ///
    /// The default view is the COMPLETE message list
    /// ([`AgentSession::full_messages_json`], upstream `session.messages`):
    /// custom/`bashExecution` records, extension `custom_message` entries and
    /// compaction/branch summary records in their own roles. A client that
    /// wants the LLM-flattened projection (custom records rendered as user
    /// text, summaries framed, `!!` records omitted) passes `"view": "llm"`;
    /// that is exactly what `get_messages` answered before this change, so it
    /// stays reachable without a new command.
    pub(super) async fn handle_get_messages(&self, value: &Value) -> CommandOutcome {
        let session = self.attached()?;
        // The read covers the resident entries: widen a paged session so the
        // client receives the whole conversation.
        ensure_full_session(&session).await?;
        let messages = match value.get("view").and_then(Value::as_str).unwrap_or("full") {
            "full" => session.full_messages_json().await,
            "llm" => session.transcript_json().await,
            other => {
                return Err(format!(
                    "invalid 'view' value: {other} (expected \"full\" or \"llm\")"
                ))
            }
        };
        // Move the array into the response; `json!` would deep-clone it.
        let mut data = serde_json::Map::new();
        data.insert(String::from("messages"), Value::Array(messages));
        Ok(Some(Value::Object(data)))
    }

    /// Upstream `getUserMessagesForForking`: the user text messages of the
    /// whole session's RAW entries, each as `{ entryId, text }`.
    ///
    /// Walks the RAW entry list, like upstream
    /// (`agent-session.ts:4378-4397`: `sessionManager.getEntries()` →
    /// `entry.type === "message"` → `entry.message.role === "user"`). The
    /// projected context is the wrong source here: after a compaction it
    /// starts at the cut point, so every user turn the summary replaced
    /// silently stopped being a fork point (PIR-BIN-139). The walk itself is
    /// shared with the phone passthrough
    /// (`crate::agent_session::fork_messages`) so both hosts answer the same
    /// list.
    pub(super) async fn handle_get_fork_messages(&self) -> CommandOutcome {
        let session = self.attached()?;
        // The branch covers the whole session, not just its tail window.
        ensure_full_session(&session).await?;
        let messages = session
            .with_session_manager(|sm| crate::agent_session::fork_messages(sm))
            .await
            .unwrap_or_default();
        let mut data = serde_json::Map::new();
        data.insert(String::from("messages"), Value::Array(messages));
        Ok(Some(Value::Object(data)))
    }

    /// Upstream `get_commands`: extension commands from the attached session's
    /// runtime, then prompt templates and skills discovered for the cwd
    /// (invocable via prompt).
    ///
    /// Every entry carries the full upstream `RpcSlashCommand.sourceInfo`
    /// (`rpc-types.ts:81-90`): `path` plus the `source`/`scope`/`origin`/
    /// `baseDir` provenance pir can establish from the resource's location,
    /// inferred exactly like upstream `resource-loader.ts`
    /// `getDefaultSourceInfoForPath`. Fields a resource genuinely lacks (an
    /// extension whose JS registry exported only a path) are filled from that
    /// path; nothing is invented for a resource with no path at all.
    pub(super) fn handle_get_commands(&self) -> CommandOutcome {
        let mut commands: Vec<Value> = Vec::new();
        // The discovery context is the one bound when this session was
        // built/attached — its cwd and the agent dir of that moment — not the
        // live process environment, so an agent-dir change cannot make an
        // attached session report another directory's commands. It is also
        // what sourceInfo provenance is resolved against.
        let resource_env = self
            .resource_env
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone();
        let (cwd, agent_dir) = match resource_env {
            Some(env) => (env.cwd, env.agent_dir),
            // No attached session: the live values are all there is.
            None => (
                std::env::current_dir().unwrap_or_else(|_| std::path::PathBuf::from(".")),
                crate::coding_agent::context::agent_dir(),
            ),
        };
        if let Ok(session) = self.attached() {
            if let Some(runtime) = session.extensions_handle() {
                for command in runtime.command_defs() {
                    let mut entry = json!({
                        "name": command.name,
                        "description": command.description,
                        "source": "extension",
                    });
                    if !command.source_info.path.is_empty() {
                        let info = command
                            .source_info
                            .clone()
                            .filled_from_path(&cwd, &agent_dir);
                        entry["sourceInfo"] = source_info_value(&info);
                    }
                    commands.push(entry);
                }
            }
            // Native (Rust backend) builtin commands live in the session's
            // `PluginHost` registry, not in the JS extension runtime above.
            // The TUI slash menu and the phone catalog enumerate this same
            // snapshot, so an RPC client must see the commands it can really
            // dispatch (`/todos`, `/memory`, `/mcp`, `/phone-start`, ...).
            // Dedupe against JS command names: the runtime registration wins
            // and keeps its sourceInfo.
            let mut seen: std::collections::HashSet<String> = commands
                .iter()
                .filter_map(|entry| entry.get("name").and_then(Value::as_str))
                .map(str::to_string)
                .collect();
            for (name, description) in session.native_plugin_command_specs() {
                if !seen.insert(name.clone()) {
                    continue;
                }
                commands.push(json!({
                    "name": name,
                    "description": description,
                    "source": "extension",
                }));
            }
        }
        // Skill/prompt-template commands come from the SESSION's installed
        // resource set — the exact list `/skill:` / `/template` expansion
        // consults. A fresh ambient discovery here used to advertise commands
        // the session could never execute, and ignored
        // `--no-skills`/`--no-prompt-templates` (a ghost command).
        if let Ok(session) = self.attached() {
            let (skills, prompt_templates) = session.prompt_resources();
            for template in &prompt_templates {
                let info = crate::extensions::SourceInfo::for_resource_path(
                    &template.file_path,
                    &cwd,
                    &agent_dir,
                );
                commands.push(json!({
                    "name": template.name,
                    "description": template.description,
                    "source": "prompt",
                    "sourceInfo": source_info_value(&info),
                }));
            }
            for skill in &skills {
                // Upstream skill source info uses the skill's own directory as
                // `baseDir` (`createSkillSourceInfo(..., baseDir: skillDir)`)
                // while the scope still comes from the containing root.
                let mut info =
                    crate::extensions::SourceInfo::for_resource_path(&skill.path, &cwd, &agent_dir);
                if let Some(parent) = skill.path.parent() {
                    info.base_dir = Some(parent.to_string_lossy().into_owned());
                }
                commands.push(json!({
                    "name": format!("skill:{}", skill.name),
                    "description": skill.description,
                    "source": "skill",
                    "sourceInfo": source_info_value(&info),
                }));
            }
        }
        Ok(Some(json!({ "commands": commands })))
    }
}

/// Prompt/steer message text: `text` first, `message` as an alias.
pub(super) fn message_text(value: &Value) -> String {
    value
        .get("text")
        .and_then(Value::as_str)
        .or_else(|| value.get("message").and_then(Value::as_str))
        .unwrap_or_default()
        .to_owned()
}

pub(super) fn current_cwd_string() -> String {
    std::env::current_dir()
        .map(|path| path.to_string_lossy().into_owned())
        .unwrap_or_else(|_| ".".to_owned())
}

/// Materialize the CLI's startup session plan for the RPC host.
///
/// `Ok(None)` is the ephemeral (`--no-session`) run: the host still attaches
/// an in-memory session (upstream `SessionManager.inMemory`), it just has no
/// storage. Every other plan opens/creates/fork its storage and passes the
/// same headless cwd guard as `attach` (`assertSessionCwdExists`,
/// session-cwd.ts:54-59) before the host starts serving.
pub(super) fn open_startup_session(
    plan: &crate::coding_agent::session_resolve::SessionPlan,
    session_dir: &Path,
) -> crate::Result<Option<SessionManager>> {
    if matches!(
        plan,
        crate::coding_agent::session_resolve::SessionPlan::Ephemeral { .. }
    ) {
        return Ok(None);
    }
    let cwd = current_cwd_string();
    let manager =
        crate::coding_agent::session_resolve::open_session_manager(plan, &cwd, session_dir)?;
    if let Some(manager) = &manager {
        if let Some(issue) = manager.missing_session_cwd() {
            return Err(anyhow::anyhow!(issue.error_message(&cwd)));
        }
    }
    Ok(manager)
}
