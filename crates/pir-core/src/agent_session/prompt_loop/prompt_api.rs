use super::*;

impl AgentSession {
    // ------------------------------------------------------------------
    // Prompt
    // ------------------------------------------------------------------

    /// Run one user prompt through the agent loop.
    ///
    /// Returns the terminal assistant message (including error stop reasons —
    /// inspect `stop_reason` / `error_message` on the message).  Events are
    /// forwarded to `on_event` as the loop runs.
    pub async fn prompt(
        &self,
        text: &str,
        on_event: EventHandler,
    ) -> crate::Result<AssistantMessage> {
        self.start_run(
            RunTrigger::User {
                text: text.to_owned(),
                images: Vec::new(),
            },
            on_event,
        )
        .await
    }

    /// Run one user prompt with image attachments (the phone host's prompt
    /// path): the images ride the same `input` transform and become image
    /// content blocks on the starting user message.
    pub async fn prompt_with_images(
        &self,
        text: &str,
        images: Vec<ContentBlock>,
        on_event: EventHandler,
    ) -> crate::Result<AssistantMessage> {
        self.start_run(
            RunTrigger::User {
                text: text.to_owned(),
                images,
            },
            on_event,
        )
        .await
    }

    /// [`Self::prompt_with_images`] with a session claim already taken by
    /// [`Self::try_claim_run`]: the caller acknowledged the prompt from the
    /// admission result (RPC `started`) and now starts exactly that run.
    pub async fn prompt_with_images_admitted(
        &self,
        text: &str,
        images: Vec<ContentBlock>,
        on_event: EventHandler,
        admission: RunAdmission,
    ) -> crate::Result<AssistantMessage> {
        self.start_run_admitted(
            RunTrigger::User {
                text: text.to_owned(),
                images,
            },
            on_event,
            admission,
        )
        .await
    }

    /// Run one custom message through the SAME setup as a prompt: compaction
    /// check, `before_agent_start` (with `messageType: "custom"`), tool
    /// loadout, pending `nextTurn` messages, handler messages and the system
    /// prompt patch (upstream `sendCustomMessage(... { triggerTurn: true })`
    /// → `_startRun({ messageType: "custom", message })`).
    ///
    /// This is what makes a run started by a custom message keep the sections
    /// `before_agent_start` handlers added for EVERY request of the run
    /// instead of patching them away after the first tool call.
    pub async fn run_custom_turn(
        &self,
        message: CustomRunMessage,
        on_event: EventHandler,
    ) -> crate::Result<AssistantMessage> {
        // An idle `pi.sendUserMessage(...)` rides this pump as a reserved
        // record (see [`PENDING_USER_RUN_TYPE`]); it is a USER run, not a
        // custom-message run: the images and text belong on the starting user
        // message and `before_agent_start` must carry the `"user"` variant.
        if let Some((text, images)) = pending_user_run_parts(&message) {
            return self
                .start_run(RunTrigger::User { text, images }, on_event)
                .await;
        }
        self.start_run(RunTrigger::Custom(message), on_event).await
    }

    /// [`Self::run_custom_turn`] with a session claim already taken by
    /// [`Self::try_claim_run`] (the RPC host acknowledged the custom run from
    /// the admission result).
    pub async fn run_custom_turn_admitted(
        &self,
        message: CustomRunMessage,
        on_event: EventHandler,
        admission: RunAdmission,
    ) -> crate::Result<AssistantMessage> {
        if let Some((text, images)) = pending_user_run_parts(&message) {
            return self
                .start_run_admitted(RunTrigger::User { text, images }, on_event, admission)
                .await;
        }
        self.start_run_admitted(RunTrigger::Custom(message), on_event, admission)
            .await
    }

    /// Atomically claim the session for a prompt run
    /// ([`SESSION_IDLE`] → [`SESSION_RUNNING`]) and return the RAII admission
    /// guard.
    ///
    /// This is the single claim point [`Self::start_run`] uses; hosts that
    /// acknowledge a prompt BEFORE the run can start (the RPC host) take it
    /// first and answer from its result. A manual compaction that wins the
    /// session between the host's preflight and its acknowledgement then
    /// surfaces as this synchronous busy error instead of an acknowledged
    /// `started` prompt whose spawned run is rejected later — the
    /// RPC-ADMISSION race.
    ///
    /// Direct [`Self::prompt`] keeps the upstream contract: during a manual
    /// compaction it is rejected synchronously, never queued.
    ///
    /// The admission is released by [`RunAdmission`]'s drop unless it is
    /// handed to [`Self::prompt_with_prepared_input_admitted`] /
    /// [`Self::run_custom_turn_admitted`] (or
    /// [`Self::prompt_with_images_admitted`]).
    pub fn try_claim_run(&self) -> crate::Result<RunAdmission> {
        // A fresh run clears the previous abort request BEFORE the claim
        // (upstream `_startRun` resets `_agentRunAbortRequested`): from the
        // CAS on, the session is RUNNING and `abort()` records the request,
        // so a store performed after the CAS would erase an abort that landed
        // in exactly that window and the run would ignore it. If another
        // owner wins the claim, the old value is restored instead — a second
        // prompt must never swallow the live run's (or compaction's) abort
        // request.
        let previous_abort_request = self.run_abort_requested.swap(false, Ordering::SeqCst);
        if let Err(owner) = self.session_state.compare_exchange(
            SESSION_IDLE,
            SESSION_RUNNING,
            Ordering::SeqCst,
            Ordering::SeqCst,
        ) {
            if previous_abort_request {
                self.run_abort_requested.store(true, Ordering::SeqCst);
            }
            return Err(run_claim_error(owner));
        }
        if std::env::var_os("PIR_DEBUG_RPC").is_some() {
            let _ = crate::coding_agent::output::write_stderr_line("[rpc-debug] start_run claimed");
        }
        // Install a fresh transition signal as soon as the claim is ours. The
        // previous run's signal stays in the slot until now; dropping it here
        // means an abort that landed before the claim (a no-op between runs)
        // can never look like an abort of THIS run, while an abort that lands
        // from here on either hits this placeholder or is recorded by
        // `abort()`'s post-abort state read. `run_prompt` captures the
        // placeholder and re-checks it after installing the run's own signal.
        {
            let mut slot = self
                .signal
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            *slot = AbortSignal::new();
        }
        Ok(RunAdmission {
            session_state: Arc::clone(&self.session_state),
            run_abort_requested: Arc::clone(&self.run_abort_requested),
            idle_notify: Arc::clone(&self.idle_notify),
            armed: true,
        })
    }

    /// Start a run (upstream `_startRun`): the session counts as busy from
    /// here on — during the compaction check and the `before_agent_start`
    /// handlers — so messages sent meanwhile queue into THIS run instead of
    /// starting a second one, `ctx.isIdle()` is false, and an abort requested
    /// meanwhile stops the run once it starts.
    pub(in crate::agent_session) async fn start_run(
        &self,
        trigger: RunTrigger,
        on_event: EventHandler,
    ) -> crate::Result<AssistantMessage> {
        let admission = self.try_claim_run()?;
        self.start_run_admitted(trigger, on_event, admission).await
    }

    /// [`Self::start_run`] with a session claim already taken by
    /// [`Self::try_claim_run`] (the host acknowledged the prompt from the
    /// admission result). The admission's placeholder signal, abort-request
    /// reset and `SESSION_RUNNING` claim are adopted as-is; only the run
    /// bookkeeping below is installed here.
    pub(in crate::agent_session) async fn start_run_admitted(
        &self,
        trigger: RunTrigger,
        on_event: EventHandler,
        admission: RunAdmission,
    ) -> crate::Result<AssistantMessage> {
        // A guard from another session must never be able to release (or
        // "start") this session's claim; dropping it releases its own.
        if !Arc::ptr_eq(&admission.session_state, &self.session_state) {
            anyhow::bail!("run admission belongs to a different agent session");
        }
        admission.disarm();
        // Native session-level fan-out: construction installed the
        // `SessionEvent` forwarder before any pre-run producer could emit;
        // keep this idempotent call as the safety net for the run path
        // (`queue_update` steering enqueues, `compaction_start`/`_end`,
        // `auto_retry_*`). A builtin-only session must deliver them to its
        // Rust plugins exactly once, just like the loop events
        // (`LoopDeps::plugin_events`).
        self.ensure_session_event_bridge();
        self.run_settling.store(false, Ordering::SeqCst);
        self.run_end_seen.store(false, Ordering::SeqCst);
        // A new run re-opens the background follow-up enqueue gate (closed by
        // the previous run's settle transition, see `BackgroundRegistry`).
        self.background.open_follow_up_queue();
        // Only a STORE-BACKED run drains queued completion frames at settle
        // (the durable `backgroundToolResult` entry is then the authoritative
        // copy). A store-less session keeps its frames queued because the
        // frame is its only delivery surface; closing the gate there would
        // drop late completions entirely.
        let background_queue_gated = self.session.is_some();
        // Push the live streaming flag so `ctx.waitForIdle()` (upstream
        // ExtensionCommandContext.waitForIdle) observes the in-flight run.
        let js = self
            .plugins
            .as_ref()
            .and_then(|plugins| plugins.js_handle())
            .cloned();
        if let Some(js) = &js {
            js.set_session_streaming(true);
        }
        // Panic/abort-safe reset: the guard releases the run's claim — and
        // clears the abort/settling flags and the extension idle cell — on
        // EVERY exit path. `run_prompt` panicking or the caller's task being
        // aborted (`prompt_task.abort()` — which unwinds nothing but drops
        // this future mid-await) would otherwise leave the session
        // permanently claimed: every later prompt rejected as "already
        // streaming", every `compact()` waiter asleep forever, and
        // extensions' `ctx.waitForIdle()` sleeping to its deadline.
        let guard = SessionStreamingGuard {
            state: Arc::clone(&self.session_state),
            run_abort_requested: Arc::clone(&self.run_abort_requested),
            run_settling: Arc::clone(&self.run_settling),
            run_end_seen: Arc::clone(&self.run_end_seen),
            background: Arc::clone(&self.background),
            background_queue_gated,
            idle_notify: Arc::clone(&self.idle_notify),
            js,
        };
        // Run diagnostics (`crate::diagnostics`): the session always collects
        // (counter-only work, no per-delta allocation) so hosts can render
        // `last_run_diagnostics()` without an env gate. The wrapper observes
        // every loop event on the way to the host's handler and forwards it
        // unchanged; retried attempts (overflow recovery) accumulate into the
        // same run's turn list. It also records the terminal `AgentEnd`
        // delivery so `is_settling()` is true from the exact moment a client
        // can observe the end of the loop (not only after `mark_settling`).
        let diagnostics = Arc::new(crate::diagnostics::RunDiagnosticsCollector::new(true));
        let on_event = {
            let diagnostics = Arc::clone(&diagnostics);
            let run_end_seen = Arc::clone(&self.run_end_seen);
            let handler = on_event;
            let wrapped: EventHandler = Arc::new(move |event: AgentEvent| {
                if matches!(event, AgentEvent::AgentEnd { .. }) {
                    run_end_seen.store(true, Ordering::SeqCst);
                }
                diagnostics.record(&event);
                handler(event);
            });
            wrapped
        };
        // Phone host run boundary: ownership flips (a run the phone did not
        // start hands control back to the CLI) and the streaming status is
        // published before the loop starts; the full snapshot follows at the
        // settle boundary below.
        self.note_phone_run_started();
        self.publish_phone_status().await;
        let result = self.run_prompt(trigger, on_event, &guard).await;
        if let Some(summary) = diagnostics.finish() {
            self.set_last_run_diagnostics(summary);
        }
        // Capture the run's abort state BEFORE releasing the claim: once the
        // guard drops, a host retry can claim the session and install a new
        // run's signal, so reading `self.signal` below could report the next
        // run's state.
        let aborted = self
            .signal
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .is_aborted();
        // Publish the failed run's settlement BEFORE the claim releases. An
        // observer that waits for idle (the RPC `abort` barrier) is otherwise
        // free to answer while this event has not even been queued, and on
        // the aborted path that is the ordering the response must not
        // violate. The comment below explains why the event is needed at all;
        // only its position relative to `drop(guard)` moved.
        if result.is_err() {
            self.emit_session_event(SessionEvent::AgentSettled { aborted });
        }
        drop(guard);
        if let Err(error) = &result {
            // Surface the run failure so hosts (and extensions) learn the run
            // died instead of silently observing a stalled streaming flag. The
            // prompt error is ALSO returned to the caller (the TUI renders it),
            // so this line is the durable log record: error level, never
            // collapsed, routed off a TUI frame.
            crate::ext_diag_fatal!("[session] prompt run failed: {error}");
            // Upstream `_runAgentPrompt`'s finally emits `agent_settled` on
            // EVERY exit, including a thrown run; without this the failed-run
            // path (an error out of `run_prompt`, before its own settle
            // emission) leaves settlement observers such as git-checkpoint /
            // pi-pretty waiting for a settle that never arrives.
            // Session-level event: unlike the plugin dispatch below, this
            // reaches `AgentSession::on_session_event` subscribers
            // unconditionally. It was already emitted above, before the claim
            // released.
            if let Some(plugins) = &self.plugins {
                emit_plugin_event(
                    plugins,
                    "run_failed",
                    serde_json::json!({
                        "type": "run_failed",
                        "error": error.to_string(),
                    }),
                )
                .await;
                emit_plugin_event(
                    plugins,
                    "agent_settled",
                    serde_json::json!({
                        "type": "agent_settled",
                        "aborted": aborted,
                    }),
                )
                .await;
            }
        }
        // Phone host settle boundary: publish a real snapshot/status/catalog
        // (and the saved-session list) whether the run succeeded or failed.
        self.publish_phone_state().await;
        result
    }

    /// The persistence sink for ONE starting message the loop appends
    /// (upstream persists a custom/user initial message at its `message_end`,
    /// agent-session.ts:1147-1167): a regular message becomes a message entry,
    /// a run started by a custom message (and each pending `deliverAs:
    /// "nextTurn"` message) keeps its custom-message entry shape. The
    /// finalized message — after any extension `message_end` replacement — is
    /// what a regular entry stores.
    ///
    /// The `entry_appended` dispatch runs AFTER the append and outside the
    /// storage lock (upstream `_emit({type: "entry_appended", entry})`), and
    /// the first append failure is recorded in `failure` so the prompt run can
    /// surface it after the loop — the pre-loop startup append used to
    /// propagate it directly.
    ///
    /// A store-less (ephemeral) session keeps its transcript in memory
    /// (`LoopResult::preamble` is what the caller appends there), but the sink
    /// is still installed — see the PIR-TUI-044 note below.
    ///
    /// PIR-TUI-044: an ephemeral run still returns a sink, but it only
    /// mirrors the append in memory — it emits the same `entry_appended`
    /// session event the stored path emits, with a minted entry id and no
    /// storage write. Upstream `--no-session` builds a real
    /// `SessionManager.inMemory` (`main.ts:365`), so its `message_end`
    /// persistence and the resulting `message_start`/`entry_appended`
    /// surfaces still fire; the TUI renders the user bubble from the run's
    /// starting `message_start` (`interactive-mode.ts:3457-3465`) and pir's
    /// TUI bridge renders it from this event instead (`terminal.rs`
    /// `session_event_bridge` → `EntryAppended`). Without the mirror an
    /// extension-driven `pi.sendUserMessage` run on `--no-session` rendered
    /// no user bubble at all.
    ///
    /// Storage-swap isolation (P1-01): `run_session_id` is the identity bound
    /// at `run_prompt` entry. A swap landing after that binding but before
    /// this write must not append the old run's prompt to the replacement
    /// session; the append helper checks it under the storage lock and the
    /// run is failed before its first provider request (continuing would have
    /// to send a request whose starting message will never be persisted).
    ///
    /// The leading system declaration of a run (upstream `_prepareRun`:
    /// `_preparePromptAndToolLoadout(...)` → `messages.unshift(updateMessage)`,
    /// agent-session.ts:2036-2083).
    ///
    /// The message is `content: ""` plus the `sections` PATCH the transcript
    /// does not carry yet: the desired set is the live prompt's rendered
    /// sections and the previous set is the transcript's replayed patches, so
    /// the FIRST prompt of a session declares the whole prompt and a later one
    /// declares only what changed — exactly upstream's
    /// `diffSystemPromptSections(getCurrentSystemMessage(messages)?.sections,
    /// buildSystemPromptSections(options))`.
    ///
    /// The tool fields are left to the loop's `declareToolChanges`, which
    /// MERGES its delta into this pending message (upstream
    /// `withToolChanges`); a host that pre-filled them would double the
    /// record. `None` when the prompt has no structured sections (an opaque
    /// host-supplied prompt) — upstream's `_preparePromptAndToolLoadout`
    /// returns `undefined` there as well.
    ///
    /// Persistence: a stored transcript gets the row appended HERE, before the
    /// starting user message, so the file opens `system → user` (upstream
    /// `_prepareRun` unshifts the message into the prompts, and
    /// `_handleAgentEvent` persists it at its `message_end` — i.e. before the
    /// user message the same run appended). The returned entry is
    /// ANNOUNCE-ONLY: the loop emits the lifecycle pair but must not append or
    /// persist a second copy. A store-less session keeps an in-memory twin in
    /// `LoopResult::preamble` (no row), so the loop appends and the caller
    /// extends its in-memory transcript.
    ///
    /// The row append runs on the blocking pool: this is an async function
    /// because the storage lock is an async mutex, and the append itself is a
    /// synchronous write (see `SessionManager::append_message_off_thread`).
    pub(in crate::agent_session) async fn prepare_initial_system_declaration(
        &self,
        transcript: &[Message],
        definitions: &[pir_ai_types::Tool],
        rendered_sections: Option<&crate::system_prompt::SystemPromptSections>,
    ) -> Option<agent_loop::PreambleMessage> {
        let facts = self
            .initial_system_declaration_facts(transcript, definitions, rendered_sections)
            .ok()
            .flatten()?;
        let timestamp = pir_ai_types::util::now_ms();
        let message = Message::System(pir_ai_types::UserMessage {
            role: pir_ai_types::UserRole::System,
            content: Vec::new(),
            tools_added: facts.tools_added,
            tools_removed: facts.tools_removed,
            sections: facts.sections,
            timestamp,
        });
        // The loop appends and persists it BEFORE the starting user message, so
        // the transcript's row order is `system → user`. The caller attaches
        // `preamble_persist_fn` (the preamble sink does NOT claim a produced-
        // message ledger ordinal: the declaration is a starting message, not
        // one the post-run batch re-appends).
        Some(agent_loop::PreambleMessage {
            message,
            wire: None,
            append: true,
            persist: None,
        })
    }

    /// The leading system declaration's three payload parts, or `None` when
    /// the transcript already carries everything the run would declare.
    pub(in crate::agent_session) fn initial_system_declaration_facts(
        &self,
        transcript: &[Message],
        definitions: &[pir_ai_types::Tool],
        rendered_sections: Option<&crate::system_prompt::SystemPromptSections>,
    ) -> crate::Result<Option<InitialSystemDeclaration>> {
        let sections = match rendered_sections {
            Some(sections) => Some(sections.clone()),
            None => self.prompt_sections_snapshot(),
        };
        let Some(sections) = sections else {
            return Ok(None);
        };
        let mut previous = crate::system_prompt::SystemPromptSections::default();
        for message in transcript {
            let Message::System(system) = message else {
                continue;
            };
            if let Some(patch) = &system.sections {
                crate::system_prompt::replay_sections_patch(&mut previous, patch);
            }
        }
        let changes = crate::system_prompt::diff_sections(&previous, &sections);
        let patch = section_patch_map(&changes);
        // Tool delta: the request's executable declarations vs the names the
        // transcript already declares (upstream `getToolStateChanges`). A
        // redefinition counts as a removal + addition (a changed schema must
        // be re-sent), which `declarations_equal` encodes.
        let tools = definitions;
        let mut recorded: Vec<pir_ai_types::Tool> = Vec::new();
        for message in transcript {
            let Message::System(system) = message else {
                continue;
            };
            for reference in system.tools_removed.iter().flatten() {
                recorded.retain(|tool| tool.name != reference.name);
            }
            for tool in system.tools_added.iter().flatten() {
                match recorded
                    .iter_mut()
                    .find(|existing| existing.name == tool.name)
                {
                    Some(existing) => *existing = tool.clone(),
                    None => recorded.push(tool.clone()),
                }
            }
        }
        let mut tools_added: Vec<pir_ai_types::Tool> = Vec::new();
        let mut tools_removed: Vec<pir_ai_types::ToolReference> = Vec::new();
        for tool in tools {
            match recorded.iter().find(|existing| existing.name == tool.name) {
                None => tools_added.push(tool.clone()),
                Some(existing) if !declarations_equal(existing, tool) => {
                    tools_added.push(tool.clone())
                }
                Some(_) => {}
            }
        }
        for tool in &recorded {
            if !tools.iter().any(|current| current.name == tool.name) {
                tools_removed.push(pir_ai_types::ToolReference {
                    name: tool.name.clone(),
                });
            }
        }
        if patch.is_empty() && tools_added.is_empty() && tools_removed.is_empty() {
            return Ok(None);
        }
        Ok(Some(InitialSystemDeclaration {
            sections: (!patch.is_empty()).then_some(patch),
            tools_added: (!tools_added.is_empty()).then_some(tools_added),
            tools_removed: (!tools_removed.is_empty()).then_some(tools_removed),
        }))
    }

    pub(in crate::agent_session) fn preamble_persist_fn(
        &self,
        append: PreambleAppend,
        failure: Arc<std::sync::Mutex<Option<anyhow::Error>>>,
        run_session_id: Option<String>,
    ) -> Option<agent_loop::PreamblePersistFn> {
        let session = self.session.clone();
        let plugins = self.plugins.clone();
        let session_events = Arc::clone(&self.session_events);
        Some(Arc::new(move |message: Message| {
            let session = session.clone();
            let plugins = plugins.clone();
            let session_events = Arc::clone(&session_events);
            let failure = Arc::clone(&failure);
            let append = append.clone();
            let run_session_id = run_session_id.clone();
            Box::pin(async move {
                // Gate the wire payload per message BEFORE cloning/serializing:
                // a TUI-only host wants user entries but never the assistant/
                // toolResult payloads its live stream already rendered.
                let dispatch_to_plugins = plugins
                    .as_ref()
                    .is_some_and(|plugins| plugins.has_handlers("entry_appended"));
                let dispatch_to_subscribers = super::notifications::entry_appended_subscriber_wants(
                    &session_events,
                    &message,
                );
                // PIR-TUI-044: a store-less (ephemeral) run has no session
                // entry to append, but upstream's in-memory manager still
                // announces the append. Mirror that announcement in memory:
                // the final (post-`message_end`) message and a minted entry
                // id, no file, no history write (the caller appends
                // `LoopResult::preamble` to the in-memory transcript).
                let Some(session) = session else {
                    if dispatch_to_subscribers
                        && super::notifications::entry_appended_user_only_subscriber_wants(
                            &session_events,
                            &message,
                        )
                    {
                        crate::agent_session::events::note_entry_appended_wire_build();
                        let message_wire = match &append.custom {
                            Some(_) => append.wire.clone(),
                            None => message_json(&message),
                        };
                        // Build and move: `json!` would re-serialize the
                        // already-built message, copying the whole payload.
                        let mut entry = serde_json::Map::with_capacity(2);
                        entry.insert(
                            "id".to_owned(),
                            JsonValue::String(crate::session_manager::new_entry_id()),
                        );
                        entry.insert("message".to_owned(), message_wire);
                        let entry_json = JsonValue::Object(entry);
                        crate::agent_session::events::emit_session_event_to(
                            &session_events,
                            SessionEvent::EntryAppended { entry: entry_json },
                        );
                    }
                    return Ok(());
                };
                // Build the wire message BEFORE moving it into storage when
                // any consumer wants the `entry_appended` payload: the append
                // takes the message by value, and the entry JSON is needed
                // after the write (this replaces a clone of the message).
                let dispatch_message_wire =
                    (dispatch_to_plugins || dispatch_to_subscribers).then(|| {
                        match &append.custom {
                            Some(_) => append.wire.clone(),
                            None => message_json(&message),
                        }
                    });
                let appended = match &append.custom {
                    Some(custom) => {
                        super::settle::append_custom_message_if_session(
                            &session,
                            run_session_id.as_deref(),
                            custom.clone(),
                        )
                        .await
                    }
                    None => {
                        super::settle::append_message_if_session(
                            &session,
                            run_session_id.as_deref(),
                            message,
                        )
                        .await
                    }
                };
                match appended {
                    Ok(Some(entry_id)) => {
                        if let Some(message_wire) = dispatch_message_wire {
                            // One wire payload per entry: the plugin dispatch
                            // and the session-level event share the same
                            // upstream `SessionEntry` shape
                            // (agent-session.ts:834). The tree is built once;
                            // the plugin face borrows it and the session event
                            // takes the SAME `entry` back out, so a consumer
                            // pair never deep-clones the message.
                            crate::agent_session::events::note_entry_appended_wire_build();
                            // Field-by-field: `json!` would re-serialize the
                            // already-built message value, deep-copying the
                            // whole assistant/tool-result payload per entry.
                            let mut entry = serde_json::Map::with_capacity(2);
                            entry.insert("id".to_owned(), JsonValue::String(entry_id));
                            entry.insert("message".to_owned(), message_wire);
                            let mut payload = serde_json::Map::with_capacity(2);
                            payload.insert(
                                "type".to_owned(),
                                JsonValue::String("entry_appended".to_owned()),
                            );
                            payload.insert("entry".to_owned(), JsonValue::Object(entry));
                            let mut payload = JsonValue::Object(payload);
                            if dispatch_to_plugins {
                                if let Some(plugins) = &plugins {
                                    emit_plugin_event_in_place(
                                        plugins,
                                        "entry_appended",
                                        &mut payload,
                                    )
                                    .await;
                                }
                            }
                            if dispatch_to_subscribers {
                                let entry = payload
                                    .as_object_mut()
                                    .and_then(|payload| payload.remove("entry"))
                                    .unwrap_or(JsonValue::Null);
                                crate::agent_session::events::emit_session_event_to(
                                    &session_events,
                                    SessionEvent::EntryAppended { entry },
                                );
                            }
                        }
                        Ok(())
                    }
                    Ok(None) => {
                        // The slot now names a different manager than the one
                        // this run bound at its start. The starting message
                        // belongs to the outgoing transcript; fail the run
                        // before the first provider request instead of
                        // sending a request whose persisted prompt was
                        // dropped.
                        tracing::debug!(
                            expected_session_id = run_session_id.as_deref().unwrap_or("<unknown>"),
                            "aborted prompt startup after the session storage was swapped"
                        );
                        let message = "session storage was replaced while the prompt was \
                                       starting; the run was aborted";
                        let mut slot = failure
                            .lock()
                            .unwrap_or_else(std::sync::PoisonError::into_inner);
                        if slot.is_none() {
                            *slot = Some(anyhow::anyhow!("{message}"));
                        }
                        Err(anyhow::anyhow!("{message}"))
                    }
                    Err(error) => {
                        let placeholder =
                            anyhow::anyhow!("starting-message persistence failed: {error}");
                        let mut slot = failure
                            .lock()
                            .unwrap_or_else(std::sync::PoisonError::into_inner);
                        if slot.is_none() {
                            *slot = Some(error);
                        }
                        Err(placeholder)
                    }
                }
            })
        }))
    }
}
