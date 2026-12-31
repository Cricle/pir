use super::*;

impl AgentSession {
    pub(in crate::agent_session) async fn run_prompt(
        &self,
        trigger: RunTrigger,
        on_event: EventHandler,
        guard: &SessionStreamingGuard,
    ) -> crate::Result<AssistantMessage> {
        let signal = AbortSignal::new();
        // Capture the transition placeholder `start_run` installed right
        // after claiming the session, then install this run's signal. The
        // placeholder is re-checked AFTER the install: an abort that landed
        // between the claim and this point aborted the placeholder, not the
        // new signal, and would otherwise be lost. (The run-abort flag is
        // re-checked too: `abort()` records it with a post-abort state read,
        // so a request overlapping the claim is observed here.)
        let previous_signal = {
            let mut slot = self
                .signal
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            std::mem::replace(&mut *slot, signal.clone())
        };
        // An abort that raced the run's start (it landed after the run
        // claimed the session but before this fresh signal existed) must stop
        // THIS run instead of being lost on the previous run's signal —
        // upstream's `agent_start` handler aborts the agent when an abort was
        // requested while the run was still starting.
        if self.run_abort_requested.swap(false, Ordering::SeqCst) || previous_signal.is_aborted() {
            signal.abort();
        }
        // R1-L1-002 / P1-01: bind this PROMPT RUN to the concrete session
        // manager installed in the slot NOW — before the first projection,
        // extension handler (`session_start` / `before_agent_start` can call
        // `ctx.newSession()`), preamble write, or sink construction can await.
        // Every run-scoped write below (starting messages, the per-message
        // sink, the post-run batch, recovery omission/compaction, boundary
        // drafts and the virtual selection) re-checks this identity under the
        // SAME storage lock as its append, so a `replace_session_storage`
        // landing anywhere in the run can never redirect old-run output into
        // the replacement transcript. The identity is read from the MANAGER,
        // not the cached `session_id`: the cache is refreshed during the swap
        // and may still name the outgoing session here.
        let persist_ledger = PersistLedger::new();
        // A background tool completion persists its `backgroundToolResult`
        // entry before enqueueing the live frame. The normal end-of-run drain
        // removes frames that lost the race to delivery; an errored or
        // aborted run skips that drain (the guard's Drop cannot await), so
        // stale frames can survive into THIS prompt and inject a duplicate on
        // top of the persisted entry. Starting a new run is the safe point to
        // drop them: every store-backed completion is already in the
        // projection. Store-less sessions keep the frame as their only
        // durable surface.
        if self.session.is_some() {
            let stale = self.background_follow_up_inbox.drain_all().await.len();
            if stale > 0 {
                tracing::debug!(
                    stale,
                    "dropped background frames left by a previous run (already persisted)"
                );
            }
        }
        // RSS-B: the head this run starts from. The completed context may be
        // parked as the next prompt's projection only when everything appended
        // since this head is append-only (no edit/compaction/branch change).
        let mut run_start_leaf = None;
        if let Some(session) = &self.session {
            let session = session.lock().await;
            let run_session_id = session.id().to_owned();
            run_start_leaf = session.leaf_id().map(str::to_owned);
            drop(session);
            persist_ledger.bind_run_session_id(Some(run_session_id));
        }
        // A new prompt invalidates any pending idle-mode cache warm task: the
        // conversation prefix is about to change. Abort the live warm's
        // signal directly (await-able) instead of bumping a polled counter.
        if let Some(warm_signal) = self
            .warm_abort
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .as_ref()
        {
            warm_signal.abort();
        }

        // Extension provider sync: apply `pi.registerProvider` definitions
        // (registered at factory time or during earlier events) to the real
        // provider registry so their models become selectable. Rust builtin
        // providers ride the same unified registry seam. Virtual models
        // (`pi.registerVirtualModel`) ride the overlay alongside them.
        if let Some(plugins) = &self.plugins {
            self.sync_plugin_providers(plugins).await;
            self.sync_plugin_virtual_models(plugins).await;
        }
        let model = self.current_model();

        // A session opened PAGED (`open_paged`) holds only a tail window. The
        // extension snapshot pushed below (`ctx.sessionManager` /
        // getEntries/getTree/getBranch) and every read this run performs must
        // see the whole transcript, so widen BEFORE the snapshot is pushed.
        // The widen is a full file parse: it runs on the blocking pool (the
        // async session lock is not held across it), not on a runtime worker.
        if let Some(session) = &self.session {
            widen_session_off_thread(session).await?;
        }

        // Build the run's context projection ONCE, before the snapshot push.
        // The snapshot used to call `build_session_projection` internally and
        // the compaction gate immediately afterwards built the same projection
        // again, so every prompt with a JS extension runtime materialized the
        // whole transcript twice before anything reached the model. The
        // prompt-start gate below reuses this projection when session_start /
        // input handlers did not move the leaf.
        //
        // A native-only plugin host (`plugins.is_some()` with no JS runtime —
        // the builtin-only TUI/SDK shape) takes the same path: its snapshot
        // push reads `entries` off this projection instead of building a
        // second transcript-sized one and dropping it. Without a push that
        // consumes it (no plugin host) or a gate that reuses it (compaction
        // off), the early build would be dropped unused, so those hosts keep
        // building at their own call sites.
        let prebuild_projection = self.event_extensions().is_some()
            || (self.plugins.is_some() && self.compaction_config().is_some());
        let mut snapshot_projection: Option<PromptProjection> = if prebuild_projection {
            match &self.session {
                Some(session) => self.project_session_with_cache(session).await.ok(),
                None => None,
            }
        } else {
            None
        };

        // Back the ctx facade with the live session/model state before any
        // event handler runs this prompt (session_start handlers read
        // `ctx.model` too).
        self.push_session_context_with_projection(
            &model,
            snapshot_projection
                .as_ref()
                .map(|(projection, _branch, _park_token)| projection),
        )
        .await;

        // Extension lifecycle: `session_start` fires exactly once, before the
        // first prompt reaches the model, and a fresh run always starts with a
        // cleared extension abort state.
        if let Some(plugins) = &self.plugins {
            if !self.session_start_sent.swap(true, Ordering::SeqCst) {
                // Whether a `session_start` handler exists decides whether the
                // post-dispatch sync below is needed at all: the sync at the top
                // of this run already applied every registration made before it,
                // and only a `session_start` handler can register something
                // between the two syncs (the `input` event is dispatched AFTER
                // this block). A handler-less session therefore syncs ONCE; the
                // second sync used to re-run every `refreshModels` refresh on
                // the first prompt (duplicate network calls / model-store
                // writes).
                let had_session_start_handlers = plugins.has_handlers("session_start");
                // Skip the fan-out when nobody declared the event: `emit`
                // hands every event to every native plugin regardless of its
                // declared `EventInterest`, and a plugin that only observes
                // `agent_settled` must not be woken (or, if its handler
                // blocks, park the run) on `session_start`.
                if had_session_start_handlers {
                    let mut payload = serde_json::json!({
                        "type": "session_start",
                        "reason": "startup",
                    });
                    if let Err(error) = plugins.emit("session_start", &mut payload).await {
                        crate::ext_diag!("[ext] session_start dispatch failed: {error}");
                    }
                    // Handlers may have registered providers in session_start;
                    // apply them (and the virtual models) before the next
                    // request. Without a handler, there is nothing new to sync.
                    self.sync_plugin_providers(plugins).await;
                    self.sync_plugin_virtual_models(plugins).await;
                }
                // Actionable notifications (setModel, setThinkingLevel,
                // setSessionName, ...) are applied rather than discarded.
                self.emit_resources_discover(plugins, "startup").await;
                self.apply_extension_notifications().await;
            }
            plugins.clear_abort().await;
        }

        // A user prompt goes through the extension `input` event (which may
        // rewrite the text and images) and through `/skill:`/`/template`
        // expansion (upstream `prompt()` does both before `_startRun`). A run
        // started by a custom message has neither: its starting message is the
        // custom message itself (`_startRun({messageType: "custom"})`).
        let (text, input_images) = match &trigger {
            RunTrigger::User { text, images } => {
                // The `input` event may rewrite the prompt text (and images)
                // before they are stored and sent to the model (upstream
                // `emitInput` parity: `images` + `streamingBehavior` ride the
                // payload).
                let input = match &self.plugins {
                    Some(plugins) => {
                        transform_prompt_input_host(plugins, text, images.clone(), None).await
                    }
                    None => PromptInputTransform {
                        text: text.clone(),
                        images: images.clone(),
                    },
                };
                // Expand `/skill:name args` and `/template args` (upstream
                // `prompt()` expands both after the extension `input` event).
                // The owned fast path moves a plain prompt through unchanged
                // (A28-F02).
                (self.expand_prompt_commands(input.text), input.images)
            }
            RunTrigger::Custom(_) => (String::new(), Vec::new()),
        };

        // Upstream `_prepareRun` performs the threshold check BEFORE
        // `before_agent_start` and before the starting message is appended
        // (agent-session.ts:1926-1935). The loop's per-turn compaction hook
        // still owns the steady-state timing; this first, session-level check
        // aligns the FIRST prompt of a run: a resumed transcript that already
        // exceeds the threshold compacts before the extension start handlers
        // observe it and before the user message enters the context. The
        // check needs an assistant usage record anywhere on the live leaf
        // path (upstream `_findLastAssistantMessage`); a trailing user message
        // does not hide it.
        //
        // The projection is REQUIRED as this run's context either way: build
        // it once here, reuse it below when the gate did not compact (the
        // prompt therefore never builds the whole transcript twice), and skip
        // the separate metadata walk the old gate ran first — one leaf-path
        // index build per prompt instead of two.
        let mut startup_projection: Option<PromptProjection> = None;
        // The prompt-start gate runs the threshold check once before the
        // starting message is persisted. If it actually starts a compaction,
        // the loop's first per-turn check is skipped: a failed append must not
        // be retried in the same run (the contract is "fail once, continue on
        // the unchanged context, retry on the next turn"). Merely calling the
        // hook below the threshold arms nothing.
        let threshold_gate = Arc::new(super::compact::ThresholdRunGate::default());
        // The gate's threshold is a FULL-request estimate (the loop's
        // compaction hook uses `estimate_request_*`), so the request's tool
        // declarations must ride the pre-context. Build the initial loadout
        // here — after `session_start`/`input` handlers registered their tools
        // and before `before_agent_start` — and hand only its definitions to
        // the gate. Without this, a session whose transcript is small but whose
        // tool declarations are large never compacts at prompt start (A2-01).
        // The settle loop still builds its own per-iteration loadout; this one
        // exists only for the gate's estimate.
        let gate_tools: Option<Vec<pir_ai_types::Tool>> = if self.compaction_config().is_some() {
            Some(
                self.build_tool_loadout(self.plugins.as_deref())
                    .await
                    .definitions,
            )
        } else {
            None
        };
        if self.compaction_config().is_some() {
            match &self.session {
                Some(session) => {
                    // Reuse the projection built for the snapshot push when no
                    // extension handler moved the leaf since. This is the
                    // common case: session_start/input handlers registered
                    // tools or rewrote the prompt but appended no entry.
                    let prebuilt = match snapshot_projection.take() {
                        Some((projection, branch, park_token)) => {
                            let live_leaf = session.lock().await.leaf_id().map(str::to_owned);
                            let projected_leaf = projection
                                .entries
                                .last()
                                .and_then(|entry| entry.source_entry.id())
                                .map(str::to_owned);
                            if live_leaf == projected_leaf {
                                Some((projection, branch, park_token))
                            } else {
                                None
                            }
                        }
                        None => None,
                    };
                    let built = match prebuilt {
                        Some(value) => Some(value),
                        None => self.project_session_with_cache(session).await.ok(),
                    };
                    if let Some((mut projection, branch, park_token)) = built {
                        // The MATERIALIZED projection decides whether the gate
                        // has an assistant usage record to inspect: a context
                        // edit can omit every assistant entry, and a trailing
                        // user message does not hide the assistant (upstream
                        // `_findLastAssistantMessage`).
                        if projection
                            .messages
                            .iter()
                            .any(|message| matches!(message, Message::Assistant(_)))
                        {
                            let pre_messages = std::mem::take(&mut projection.messages);
                            // Hand the hook the snapshot it would otherwise
                            // rebuild: this projection's per-entry metadata
                            // (the same builder the run's parked snapshot
                            // uses) plus its branch. The leaf check above
                            // already proved the live session ends on this
                            // projection's leaf, so without it the hook
                            // re-read the same session twice
                            // (`projection_entry_meta` + `branch_path_shared`)
                            // on every prompt — two full-transcript walks for
                            // data held right here (R2).
                            let gate_snapshot = (
                                Arc::new(compaction::ProjectionEntryMeta::from_projection(
                                    &projection.entries,
                                )),
                                Arc::new(branch.clone()),
                            );
                            // Reuse the loop's own threshold hook (same config
                            // read, threshold basis, `session_before_compact`
                            // interception, persistence, and session events).
                            let hook = self.compaction_hook(
                                Arc::clone(&self.compaction),
                                Some(gate_snapshot),
                                Some(self.threshold_model_for(&model)),
                                Some(Arc::clone(&threshold_gate)),
                                persist_ledger.run_session_id(),
                            );
                            let pre_context = Arc::new(Context {
                                system_prompt: self.system_prompt_snapshot(),
                                messages: pre_messages,
                                tools: gate_tools.clone(),
                            });
                            let returned = hook(Arc::clone(&pre_context)).await;
                            if threshold_gate
                                .attempted
                                .load(std::sync::atomic::Ordering::SeqCst)
                            {
                                threshold_gate
                                    .skip_next
                                    .store(true, std::sync::atomic::Ordering::SeqCst);
                            }
                            // The hook returns the SAME context on every
                            // non-compaction path; a compaction returns a
                            // rebuilt one (and the prompt-start projection is
                            // then stale).
                            if Arc::ptr_eq(&pre_context, &returned) {
                                drop(returned);
                                if let Some(context) = Arc::into_inner(pre_context) {
                                    projection.messages = context.messages;
                                    startup_projection = Some((projection, branch, park_token));
                                }
                            }
                        } else {
                            // Not a compaction candidate, but the projection is
                            // exactly the run context.
                            startup_projection = Some((projection, branch, park_token));
                        }
                    }
                }
                None => {
                    let pre_messages = history_owned(self.history_snapshot());
                    if pre_messages
                        .iter()
                        .any(|message| matches!(message, Message::Assistant(_)))
                    {
                        let hook = self.compaction_hook(
                            Arc::clone(&self.compaction),
                            None,
                            Some(self.threshold_model_for(&model)),
                            Some(Arc::clone(&threshold_gate)),
                            persist_ledger.run_session_id(),
                        );
                        let pre_context = Arc::new(Context {
                            system_prompt: self.system_prompt_snapshot(),
                            messages: pre_messages,
                            tools: gate_tools.clone(),
                        });
                        let _ = hook(pre_context).await;
                        if threshold_gate
                            .attempted
                            .load(std::sync::atomic::Ordering::SeqCst)
                        {
                            threshold_gate
                                .skip_next
                                .store(true, std::sync::atomic::Ordering::SeqCst);
                        }
                    }
                }
            }
        }

        // `before_agent_start`: handlers may override the system prompt for
        // this run and inject a custom message ahead of the turn. The event is
        // a union on `messageType` (upstream `BeforeAgentStartEvent`): a user
        // run carries `prompt`/`images`, a custom run carries the starting
        // `message` and no `prompt`.
        let mut run_system_prompt = self.system_prompt_snapshot();
        // PIR-BIN-119: when a handler mutated `systemPromptOptions`, the
        // dispatch rendered the prompt and returns its structured sections;
        // the run's declaration records THOSE, so the transcript replays what
        // the model saw (a `memory_brief` section included) rather than the
        // pre-dispatch cache snapshot.
        let mut run_system_prompt_sections: Option<crate::system_prompt::SystemPromptSections> =
            None;
        // A `before_agent_start` handler may replace the prompt for this run;
        // that decision is fixed, so the per-iteration refresh below must not
        // overwrite it (D6).
        let mut run_system_prompt_overridden = false;
        // The normalized `BuildSystemPromptOptions` the live prompt was
        // derived from (upstream `_baseSystemPromptOptions`, agent-session.ts:
        // 1735-1750). Handlers may mutate it in place; the renderer below is
        // the same ordered section builder the session itself uses, so
        // `sections`/`selectedTools`/`toolSnippets`/`skills` edits take effect
        // exactly like upstream's `systemPromptOptions`.
        // The snapshot pushes itself into the runtime (cached by a fingerprint),
        // backing `ctx.getSystemPromptOptions()` and the event below.
        //
        // Only build it when something can read it: a JS runtime (the
        // `ctx.getSystemPromptOptions()` host op) or a `before_agent_start`
        // handler (the event payload). A builtin-only plan has no JS consumer,
        // and the snapshot's context-file/skill discovery was otherwise a
        // second full discovery pass on the first prompt.
        let prompt_options = if self
            .extensions
            .as_ref()
            .is_some_and(|extensions| extensions.has_js_runtime())
            || self
                .plugins
                .as_ref()
                .is_some_and(|plugins| plugins.has_handlers("before_agent_start"))
        {
            self.system_prompt_options_snapshot()
        } else {
            JsonValue::Null
        };
        if let Some(plugins) = &self.plugins {
            if plugins.has_handlers("before_agent_start") {
                let before = dispatch_before_agent_start_with_rules(
                    plugins,
                    BeforeAgentStartDispatch {
                        prompt: match &trigger {
                            RunTrigger::User { .. } => Some(text.as_str()),
                            RunTrigger::Custom(_) => None,
                        },
                        message: match &trigger {
                            RunTrigger::Custom(message) => Some(message.to_json()),
                            RunTrigger::User { .. } => None,
                        },
                        system_prompt: self.effective_system_prompt(),
                        system_prompt_options: prompt_options.clone(),
                        images: &input_images,
                    },
                    self.package_dir.as_deref(),
                    self.performance.profile()
                        != crate::config::settings::PerformanceProfile::Efficient,
                )
                .await;
                run_system_prompt_sections = before.system_prompt_sections;
                if let Some(prompt) = before.system_prompt {
                    run_system_prompt = Some(prompt);
                    run_system_prompt_overridden = true;
                }
                // PIR-BIN-120: a handler that edited `selectedTools` (or called
                // `setActiveTools` during this dispatch) chooses this run's
                // active set. Write it into the session's override cell before
                // the settle loop builds the loadout, exactly like upstream
                // `_prepareRun` applying `_applyToolLoadout(options.selectedTools)`
                // before `_preparePromptAndToolLoadout`. The loadout's
                // `active_names_after` normalizes order and drops unknown names.
                if let Some(names) = before.selected_tools {
                    if let Ok(mut override_names) = self.active_tools_override.write() {
                        *override_names = Some(names);
                    }
                }
                for message in before.injected_messages {
                    self.enqueue_steering(agent_loop::PromptMessage::text(message));
                }
            }
            // The session counts as busy while a run starts (upstream
            // `_startRun` sets the flag before `_prepareRun`), so a
            // `pi.sendMessage()` made by a `before_agent_start` handler goes
            // into the STARTING run instead of starting a second one. Drain the
            // notifications the handlers just queued so they join this run's
            // first request (`consume_send_message` steers while busy).
            self.apply_extension_notifications().await;
        }

        // Upstream `_startRun` calls `_recordSelection()` right after
        // `_prepareRun` (compaction + start handlers) and before
        // `agent.prompt()`: tree navigation can leave the latest
        // `thinking_level_change` on an abandoned branch, so the live level is
        // recorded on the branch this turn continues (#11888).
        self.record_thinking_level_selection().await;

        let stream_options = self.stream_options(Some(signal.clone()));

        // `before_provider_headers` rides the per-request transport hooks
        // (`stream_options_with_actor_hooks`), so prompts, compaction/branch
        // summaries and print all observe the same event before auth headers
        // are applied.

        // The steering/follow-up queues are polled below; the per-request
        // transport hooks (`before_provider_request` / `after_provider_response`)
        // ride `StreamOptions` — see `stream_options()`.

        // The run polls the session's live steering/follow-up queues instead
        // of taking ownership of them: a failed prompt can never disable
        // steering/follow-up delivery, and `clear_queue` can drop queued
        // messages while a run is in flight. Each drain applies the mode
        // current at poll time (upstream `PendingMessageQueue.mode`), so a
        // mode change takes effect at the next turn of a running session.
        let steering = self.steering_inbox.clone();
        let follow_up = self.follow_up_inbox.clone();
        // A drained steer/follow-up gets its images normalized with the MODEL
        // CURRENT AT DELIVERY (upstream `#11738`), and `images.autoResize`
        // gates the work exactly like the idle prompt path.
        let queued_image_delivery = super::QueuedImageDelivery::new(
            self.session_settings().settings.image_auto_resize(),
            Arc::clone(&self.model),
        );

        // The run's starting message (upstream `_prepareRun`): the user prompt,
        // or the custom message that started the run. Pending
        // `deliverAs: "nextTurn"` custom messages ride alongside it.
        let pending_next_turn = self.take_pending_next_turn_messages();
        let starting = match &trigger {
            RunTrigger::User { .. } => user_message(&text, input_images),
            // A custom message projects into the model context as a user text
            // message (upstream keeps role "custom" and `convertToLlm` renders
            // it as user text; pir renders it directly).
            RunTrigger::Custom(message) => custom_run_user_message(message),
        };
        // The wire shape of the starting message: the custom message carries
        // its own shape (`customType`/`content`/`display`/`details`) for the
        // message events, like the idle `sendMessage` append path.
        let starting_json = match &trigger {
            RunTrigger::User { .. } => message_json(&starting),
            RunTrigger::Custom(message) => message.to_json(),
        };
        // The starting messages are handed to the loop as preamble entries
        // that the loop APPENDS itself: it emits their lifecycle
        // (`agent_start` → `turn_start` → `message_start`/`message_end`), and
        // only the finalized message — after any extension `message_end`
        // replacement — enters the context and session storage (upstream
        // `_handleAgentEvent` persists `message_end` after the extension
        // dispatch). The startup append therefore no longer happens before the
        // run: the projection below covers the prior transcript and the loop
        // appends the starting messages on top.
        let preamble_failure: Arc<std::sync::Mutex<Option<anyhow::Error>>> =
            Arc::new(std::sync::Mutex::new(None));
        let mut preamble: Vec<agent_loop::PreambleMessage> =
            Vec::with_capacity(1 + pending_next_turn.len());
        let starting_append = PreambleAppend {
            custom: match &trigger {
                RunTrigger::User { .. } => None,
                RunTrigger::Custom(message) => Some(message.clone()),
            },
            wire: starting_json.clone(),
        };
        preamble.push(agent_loop::PreambleMessage {
            message: starting.clone(),
            wire: match &trigger {
                RunTrigger::User { .. } => None,
                RunTrigger::Custom(_) => Some(starting_json.clone()),
            },
            append: true,
            persist: self.preamble_persist_fn(
                starting_append,
                Arc::clone(&preamble_failure),
                persist_ledger.run_session_id(),
            ),
        });
        for message in &pending_next_turn {
            let projection = custom_run_user_message(message);
            let wire = message.to_json();
            preamble.push(agent_loop::PreambleMessage {
                message: projection,
                wire: Some(wire.clone()),
                append: true,
                persist: self.preamble_persist_fn(
                    PreambleAppend {
                        custom: Some(message.clone()),
                        wire,
                    },
                    Arc::clone(&preamble_failure),
                    persist_ledger.run_session_id(),
                ),
            });
        }
        // The loop appends/persists the starting messages at their
        // `message_end`; the context here is the prior transcript only.
        //
        // RSS-B: when compaction is disabled the prompt-start gate never ran,
        // so the extension snapshot's projection (built before the handlers)
        // is the only candidate run context. Promote it instead of paying a
        // second full projection; D4 below still rejects it if a handler moved
        // the leaf.
        if startup_projection.is_none() {
            startup_projection = snapshot_projection.take();
        }
        //
        // D4 (stale reuse): `before_agent_start` handlers can append session
        // entries AFTER the gate's projection was built — `setSessionName`,
        // `setModel`, `pi.appendEntry`, or `pi.sendMessage({triggerTurn:
        // false})`, which persists a model-visible custom message. Reusing
        // that projection would drop such a message from this run's first
        // request (the loop's context is the projection plus its own starting
        // messages), so reuse it only while the session still ends on the
        // leaf the projection ended on; otherwise rebuild from the live
        // session. The projection's last entry is the projected path leaf.
        if let Some((projection, _, _)) = startup_projection.as_ref() {
            if let Some(session) = &self.session {
                let live_leaf = session.lock().await.leaf_id().map(str::to_owned);
                let projected_leaf = projection
                    .entries
                    .last()
                    .and_then(|entry| entry.source_entry.id())
                    .map(str::to_owned);
                if live_leaf != projected_leaf {
                    startup_projection = None;
                }
            }
        }
        let mut projected: Option<ProjectionSnapshot> = None;
        // Whether the ephemeral (store-less) trim above dropped anything; only
        // the `None` (no session store) arm can set it (PIR-BIN-075).
        let mut ephemeral_trim = EphemeralTrim::default();
        // R3: the park proof of the projection the loop's context is built
        // from (see [`PromptProjection`]); `None` forces the full park
        // validation, exactly today's behavior.
        let mut park_token: Option<crate::session_manager::projection::ParkToken> = None;
        let mut messages = match &self.session {
            Some(session) => match startup_projection.take() {
                // The prompt-start projection was already built for the
                // compaction gate and the gate did NOT compact: reuse it
                // (messages + branch metadata) instead of rebuilding the
                // transcript.
                Some((projection, branch, token)) => {
                    park_token = token;
                    let metas =
                        compaction::ProjectionEntryMeta::from_projection(&projection.entries);
                    projected = Some((Arc::new(metas), Arc::new(branch)));
                    projection.messages
                }
                None => {
                    let (projection, branch, token) =
                        self.project_session_with_cache(session).await?;
                    park_token = token;
                    // Snapshot = per-entry METADATA only (shared source entries +
                    // message counts); the messages are moved into the loop's
                    // context below and the hook slices THAT list, so a
                    // transcript-sized session is materialized exactly once (the
                    // projection aggregate) instead of once per entry plus once
                    // for the aggregate plus once for the branch.
                    let metas =
                        compaction::ProjectionEntryMeta::from_projection(&projection.entries);
                    projected = Some((Arc::new(metas), Arc::new(branch)));
                    projection.messages
                }
            },
            None => {
                let mut history = self
                    .history
                    .write()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                let slot = Arc::make_mut(&mut *history);
                // A store-less session holds appended `triggerTurn: false`
                // custom messages in memory (upstream `_appendCustomMessage`
                // writes them into the session manager); they precede the
                // starting message so they ride the first request, matching
                // the order a persisted session projects them in.
                for message in self.take_pending_setup_messages() {
                    slot.push(custom_run_user_message(&message));
                }
                let trim = trim_ephemeral_history(
                    slot,
                    MAX_EPHEMERAL_HISTORY_MESSAGES,
                    MAX_EPHEMERAL_HISTORY_TOKENS,
                );
                ephemeral_trim = trim;
                slot.clone()
            }
        };
        // PIR-BIN-075: the trim above is a pir-only bound (upstream keeps the
        // whole in-memory transcript), so it must never be silent. Announced
        // after the history lock is released: the notice emits a session event,
        // and a subscriber must not run under the history write guard.
        self.announce_ephemeral_history_trim(ephemeral_trim);

        // The agent loop runs until it settles. An `agent_before_settle`
        // handler returning `continue: true` guarantees exactly one more
        // provider request (upstream boundary semantics), so the loop is
        // re-entered with the refreshed session context (bounded).
        // Run-local record of the virtual registration a request routed under
        // (upstream `_installAgentRequestProjection`). P10: it does NOT stamp
        // the produced messages — those keep the PHYSICAL identity their stream
        // named (upstream `agent-session.ts:614-637`) — it only drives the
        // branch's `model_change` selection recorded at settle.
        let routed_registration: Arc<
            std::sync::Mutex<Option<crate::ai::virtual_::VirtualModelRegistration>>,
        > = Arc::new(std::sync::Mutex::new(None));
        // Per-message persistence LEDGER: the sink claims one ordinal per
        // produced message (upstream persists each `message_end` during the
        // run, agent-session.ts:1144-1163) and the post-run batch asks the
        // ledger per ordinal whether that message is already handled. Per-
        // ordinal identity (not a count) makes the split exact when the sink
        // intentionally omits a message (overflow recovery) or a write fails:
        // a failed write installs a barrier and the batch re-appends the
        // unhandled tail in order. The ledger (with its run-start session
        // identity) is created at the top of `run_prompt`. See
        // [`PersistLedger`].
        let mut first_iteration = true;
        let mut settle_iterations = 0usize;
        // Post-run context-overflow recovery state (upstream
        // `_overflowRecoveryAttempted`, one compact-and-retry attempt per
        // prompt): `recovery_context` carries the compacted retry context.
        let mut overflow_recovery_attempted = false;
        let mut recovery_context: Option<Context> = None;
        // Session-backed overflow retry (upstream `_runAutoCompaction
        // ("overflow")`): one durable compact-and-retry per prompt — the
        // transcript persists WITHOUT the failed attempt, the recovery
        // compaction is appended to session storage as a compaction entry,
        // and the retry context is rebuilt from the session projection.
        let mut overflow_session_retry = false;
        let mut result = 'settle: loop {
            settle_iterations += 1;
            let messages = if let Some(recovered) = recovery_context.take() {
                // Overflow recovery retry: the compacted context replaces the
                // projection (the failed attempt was omitted from storage).
                recovered.messages
            } else if first_iteration {
                first_iteration = false;
                std::mem::take(&mut messages)
            } else {
                match &self.session {
                    // D6: the projection is transcript-sized blocking work;
                    // build it on the blocking pool, not on a runtime worker
                    // while holding the async session lock. A projection error
                    // ABORTS this run (like the first iteration): silently
                    // continuing with an EMPTY context would send a request
                    // with no history and write its reply back into the real
                    // transcript.
                    Some(session) => project_session_messages_off_thread(session).await?,
                    None => history_owned(self.history_snapshot()),
                }
            };
            // Re-merge plugin tools and build the model-facing loadout before
            // each settle iteration: `session_start` (and runtime command
            // dispatch) can register tools after construction, and the loadout
            // decides which tools are declared vs callable-only (exposure
            // model).
            //
            // The MCP discovery activation runs first (upstream
            // `ensureDiscoveryActive` in the mcp extension's `session_start`
            // handler): the servers' configured exposures may ask for
            // `codemode`/`tool_search` to be active, and the write must land
            // before this iteration's loadout is built. It is idempotent, so
            // running it per iteration also covers servers registered
            // mid-session.
            self.ensure_discovery_active();
            let loadout = self.build_tool_loadout(self.plugins.as_deref()).await;
            if !run_system_prompt_overridden {
                // D6: the loadout build may have rebuilt the context-derived
                // prompt because the active set changed (tool_search, MCP
                // discovery, `setActiveTools`). Reading it per settle
                // iteration keeps the request's system prompt in step with
                // the declarations the SAME iteration sends; upstream
                // re-runs `_rebuildSystemPrompt` on the change and applies it
                // on the next agent turn. A `before_agent_start` rewrite is
                // this run's fixed choice and is left alone.
                run_system_prompt = self.system_prompt_snapshot();
            }
            // SHARED: the registry is handed to the loop (which clones the Arc
            // once per nested executor) and the nested-callable view; the
            // former `Arc::clone` here duplicated the registry handle, not its
            // contents, so this is only the naming.
            let tools = Arc::clone(&loadout.registry);
            let current_model = self.current_model();

            // The leading system declaration (upstream `_prepareRun`:
            // `_preparePromptAndToolLoadout(result.systemPromptOptions)` then
            // `messages.unshift(updateMessage)` — agent-session.ts:2036-2083).
            // It is built from the SAME sections the live prompt renders
            // (`prompt_sections_snapshot`) and the SAME definitions this
            // iteration requests (`loadout.definitions`), diffed against what
            // the transcript already replays — upstream's
            // `diffSystemPromptSections` + `getToolStateChanges`.
            //
            // Order: the loop's `runAgentLoop` announces
            // `initialMessages = declareToolChanges(context, prompts)` BEFORE
            // the prompts (agent-loop.ts:119-131, :342-372). Handing the
            // declaration to the loop as the FIRST preamble entry reproduces
            // that; the loop's own per-request `declareToolChanges` then finds
            // the transcript already declares this set and stays silent.
            if let Some(mut declaration) = self
                .prepare_initial_system_declaration(
                    &messages,
                    &loadout.definitions,
                    run_system_prompt_sections.as_ref(),
                )
                .await
            {
                // The preamble sink (not the produced-message sink): a
                // starting message must not claim a ledger ordinal, or the
                // post-run batch would mistake the ordinal that follows for
                // already-persisted and skip the run's aborted terminal
                // (`rpc_new_session_mid_stream_aborts_and_preserves_the_outgoing_turn`).
                declaration.persist = self.preamble_persist_fn(
                    PreambleAppend {
                        custom: None,
                        wire: serde_json::to_value(&declaration.message)
                            .unwrap_or(serde_json::Value::Null),
                    },
                    Arc::clone(&preamble_failure),
                    persist_ledger.run_session_id(),
                );
                preamble.insert(0, declaration);
            }

            // Session environment for tools that spawn their own agent runs (the
            // `subagent` builtin): the dispatch defaults (model/thinking) mirror
            // upstream `ctx.model`/`ctx.thinkingLevel`. The UI/trust posture
            // mirrors the headless hosts' no-UI reality: the project-agent
            // confirm gate takes its safe path only when a host declares a UI.
            let session_env =
                Arc::new(crate::agent::tool_execution::ToolSessionEnv {
                    live_model: Some(Arc::clone(&self.model)),
                    live_thinking: Some(Arc::clone(&self.thinking)),
                    provider_registry: Arc::clone(&self.registry),
                    model: current_model.clone(),
                    thinking: self.current_thinking(),
                    session_id: self.session_id(),
                    session_file: self.session_path(),
                    base_tools: Arc::clone(&self.tools),
                    has_ui: false,
                    project_trusted: crate::extensions::project_trust::resolve_project_trust(
                        &self.cwd,
                        self.agent_dir(),
                    ),
                    // Subagent discovery follows THIS session's agent
                    // directory (`<agent-dir>/agents`), so an SDK agent built
                    // with an explicit `.agent_dir(..)` never falls back to
                    // the process `~/.pi/agent/agents`.
                    user_agents_dir: Some(self.agent_dir().join("agents")),
                    // Child sessions are built against the SAME directory
                    // (models.json/auth.json/settings), never the process
                    // environment a later `PIR_AGENT_DIR` change may point
                    // elsewhere.
                    agent_dir: Some(self.agent_dir().to_path_buf()),
                    credential: self.explicit_tool_credential(),
                    on_update: self.tool_update_channel(),
                    live_tools: Some(Arc::clone(&tools)),
                    active_override: Some(Arc::clone(&self.active_tools_override)),
                    // The model-facing background controls act on THIS session's
                    // registry (a subagent's child session has its own, built by
                    // `AgentSession::new`), never a parent's.
                    background: Some(Arc::new(background::SessionBackgroundControl::new(
                        Arc::clone(&self.background),
                    ))
                        as Arc<dyn crate::agent::tool_execution::BackgroundControl>),
                    read_ledger: Arc::clone(&self.read_ledger),
                    performance: self.performance.clone(),
                    // The agent-to-agent conversation's parent side
                    // (`send_to_parent`): tools read the same weak handle the
                    // session installed on itself at construction.
                    session: self
                        .self_weak
                        .read()
                        .unwrap_or_else(std::sync::PoisonError::into_inner)
                        .clone(),
                });

            let deps = LoopDeps {
                tools,
                scheduler: self.scheduler.clone(),
                // Host-installed per-tool lifecycle hooks (upstream
                // `AgentLoopConfig.beforeToolCall`/`afterToolCall`). The
                // scheduler already owns the extension/plugin `tool_call` and
                // `tool_result` faces (H2 timing: after validation / before
                // `tool_execution_end`); these hooks run AROUND execution
                // inside the same scheduler pass, so neither face is
                // re-dispatched.
                hooks: self.tool_hooks(),
                follow_up: Some(follow_up_fn(
                    follow_up.clone(),
                    Arc::clone(&self.pending_messages),
                    Arc::clone(&self.follow_up_mode),
                    Arc::clone(&self.queue_mirror),
                    Arc::clone(&self.session_events),
                    queued_image_delivery.clone(),
                )),
                background_follow_up: Some({
                    let inbox = self.background_follow_up_inbox.clone();
                    Box::new(move || {
                        let inbox = inbox.clone();
                        Box::pin(
                            async move { inbox.drain(crate::agent_session::QueueMode::All).await },
                        )
                    })
                }),
                cwd: self.cwd.clone(),
                max_turns: if self.performance.effective_hard_turn_budget() > 0 {
                    self.max_turns
                        .min(self.performance.effective_hard_turn_budget())
                } else {
                    self.max_turns
                },
                tool_result_max_bytes: self.performance.effective_tool_result_max_bytes(),
                soft_turn_budget: self.performance.effective_soft_turn_budget(),
                max_total_tokens: self.performance.effective_max_total_tokens(),
                // Agent-level turn retry (`settings.retry`, upstream
                // `_prepareRetry`): resolved from the same merged settings the
                // session's other knobs use, and read per prompt so a settings
                // edit applies to the next run. The SDK's transport-level
                // retry override (`set_retry`) is a different budget.
                // `set_auto_retry_enabled(false)` gates BOTH budgets, exactly
                // like upstream's shared `autoRetryEnabled` setting.
                retry: self
                    .auto_retry_enabled()
                    .then(|| self.session_settings().agent_retry_policy())
                    .flatten(),
                // Agent-level retry lifecycle (upstream
                // `_prepareRetry` → `auto_retry_start` / `_finishCancelledRetry`
                // / post-run end, agent-session.ts:220-222,3781-3862). The
                // transport's own retry observers are installed separately on
                // `StreamOptions`; this sink only ever sees the loop's
                // re-issued turns.
                retry_events: Some({
                    let events = Arc::clone(&self.session_events);
                    Arc::new(move |event: agent_loop::AgentRetryEvent| {
                        let session_event = match event {
                            agent_loop::AgentRetryEvent::Start {
                                attempt,
                                max_attempts,
                                delay_ms,
                                error_message,
                            } => SessionEvent::AutoRetryStart {
                                attempt,
                                max_attempts,
                                delay_ms,
                                error_message,
                            },
                            agent_loop::AgentRetryEvent::End {
                                success,
                                attempt,
                                final_error,
                            } => SessionEvent::AutoRetryEnd {
                                success,
                                attempt,
                                final_error,
                            },
                        };
                        super::events::emit_session_event_to(&events, session_event);
                    })
                }),
                // The AGENT-LAYER backoff's cancel handle (PIR-BIN-100):
                // `abort_retry()` fires it, so Esc during a status-class
                // countdown stops the wait instead of letting the ladder run.
                retry_wait_abort: Some(Arc::new(self.retry_wait_cancel.clone())),
                extensions: self.event_extensions().cloned(),
                // The unified host's NATIVE plugin fan-out (Rust builtins +
                // inline plugins): `extensions` above is the JS face, and the
                // host is passed separately so a builtin-only plan (plan-only
                // handle, no JS runtime) still delivers agent events to
                // native plugins exactly once (the JS adapter inside the host
                // is skipped by `emit_native`).
                plugin_events: self.plugins.clone(),
                // MCP reach readiness (upstream the mcp extension's
                // `tool_call` handler): each batch waits for the servers its
                // calls may reach before they execute.
                tool_call_wait: self.tool_call_wait_hook(),
                // Assistant `message_end` repair (the `tool-repair` builtin,
                // scope doc §2): the finalized message passes through the
                // native repair pipeline before the terminal assignment,
                // context push, persistence, and tool-call extraction. `None`
                // without the builtin (zero loop change).
                message_end_repair: self.tool_repair_hook(),
                model: Some(current_model.clone()),
                thinking_level: self.current_thinking(),
                finish_turn: self.turn_end_boundary_hook(
                    self.finish_turn
                        .read()
                        .unwrap_or_else(std::sync::PoisonError::into_inner)
                        .clone(),
                    persist_ledger.run_session_id(),
                ),
                prepare_request: self
                    .virtual_routing_prepare_request(Arc::clone(&routed_registration)),
                nested_callable: Some(Arc::clone(&loadout.nested_callable)),
                session_env: Some(session_env),
                // The session's OWN commit tracker: placeholder gates (A1) and
                // the tool-batch barrier (B1) are runtime-scoped, so a
                // concurrent session can never open this one's gates.
                commit_tracker: Some(self.background.commit_tracker()),
                ..LoopDeps::default()
            };
            let event_stream: EventStreamFn = match &self.event_stream {
                Some(shared) => {
                    let shared = Arc::clone(shared);
                    Box::new(move |request: ProviderRequest| shared(request))
                }
                None => super::providers::session_registry_event_stream(
                    Arc::clone(&self.registry),
                    self.provider_session_key(),
                    current_model.clone(),
                    // The run bakes one `StreamOptions` snapshot; the stream
                    // closure and the loop's request share it (a clone of the
                    // small options struct, not of the registry or the
                    // transcript). The session key keeps provider/OAuth
                    // resolution inside this session's overlay (SNAP8 P2-1).
                    stream_options.clone(),
                    // Read once per run (upstream reads the setting
                    // dynamically per request; a settings change mid-run is a
                    // TUI concern, not a request contract).
                    self.session_settings().settings.block_images(),
                ),
            };
            let loop_options = LoopOptions {
                events: Some(on_event.clone()),
                event_interest: self.event_interest(),
                steering: Some(steering_fn(
                    steering.clone(),
                    Arc::clone(&self.pending_messages),
                    Arc::clone(&self.steering_mode),
                    Arc::clone(&self.queue_mirror),
                    Arc::clone(&self.session_events),
                    queued_image_delivery.clone(),
                )),
                // Per-message persistence (upstream agent-session.ts:1144-1163):
                // every message the loop appends is written to session storage
                // at its `message_end`, so a mid-run crash loses nothing. The
                // failed overflow/length attempt is persisted here too; the
                // post-run recovery omits it and its derived tool results
                // together (see `omit_recovery_attempt_entries` below).
                //
                // P10: the sink stamps the registration it is handed onto every
                // persisted assistant, so it gets a cell that is never filled.
                // A routed run must keep the PHYSICAL identity its stream named
                // on the stored response (upstream `agent-session.ts:614-637`):
                // the next turn replays the transcript against that same
                // physical model, and a virtual id here made
                // `transform_messages`' `is_same_model` report a different
                // model — dropping every signed thinking block (Anthropic
                // thinking replay, OpenAI-Responses encrypted reasoning) on
                // precisely the routed runs. The virtual SELECTION is recorded
                // separately, as a branch `model_change` after the run.
                persist_message: self.persist_message_sink(
                    Arc::new(std::sync::Mutex::new(None)),
                    Arc::clone(&persist_ledger),
                ),
                // A virtual selection checks the compaction threshold against
                // the model the request is ROUTED to (upstream checks
                // `route.model` in prepareRequest). The hook reads the live
                // config, so `set_auto_compaction` applies immediately.
                compaction: Some(self.compaction_hook(
                    Arc::clone(&self.compaction),
                    projected.take(),
                    Some(self.threshold_model_for(&current_model)),
                    Some(Arc::clone(&threshold_gate)),
                    persist_ledger.run_session_id(),
                )),
                event_stream: Some(event_stream),
                // Generic loop hooks (upstream `transformContext` /
                // `prepareNextTurn`): the session's own per-turn work
                // (compaction, virtual-model routing, prompt/loadout refresh)
                // rides the dedicated seams above/below, so the generic hooks
                // stay unset for session runs. An embedder that drives
                // `agent_loop` directly can install them.
                transform_context: None,
                // Upstream `AgentSession.prepareNextTurnWithContext` returns
                // the LIVE `agent.state.model` / thinking level at every turn
                // boundary (agent-session.ts:904-931). `deps.model` above is
                // the run-start snapshot, so without this seam a `set_model`
                // or `set_thinking_level` issued while a run is streaming
                // would never reach the run's next request. The hook reads
                // the same interior-mutable cells the session mutators write,
                // keeping the in-flight request on its old model while the
                // next request picks up the new one.
                prepare_next_turn: Some({
                    let live_model = Arc::clone(&self.model);
                    let live_thinking = Arc::clone(&self.thinking);
                    Arc::new(
                        move |_completed: Arc<crate::agent::agent_loop::PrepareNextTurnContext>| {
                            let model = live_model
                                .read()
                                .unwrap_or_else(std::sync::PoisonError::into_inner)
                                .clone();
                            let thinking = *live_thinking
                                .read()
                                .unwrap_or_else(std::sync::PoisonError::into_inner);
                            Box::pin(async move {
                                Some(PrepareNextTurnUpdate {
                                    model: Some(model),
                                    thinking_level: Some(thinking),
                                    ..PrepareNextTurnUpdate::default()
                                })
                            })
                        },
                    )
                }),
                // The session hook only reads the live model/thinking cells;
                // it never inspects the completed-turn snapshot. Skipping the
                // per-turn assistant/tool-result clone is a pure RSS win.
                prepare_next_turn_needs_completed: false,
                // First iteration only: the starting prompt/next-turn
                // messages the loop appends and persists itself (see the
                // binding above).
                preamble: std::mem::take(&mut preamble),
                preamble_messages: Vec::new(),
                // The loop seeds its declared-tool set from the projected
                // transcript's system declarations. Session runs always pass
                // the materialized projection above, so `None` keeps exactly
                // that behavior (the field exists for hosts that stream the
                // history instead).
                initial_declared_tools: None,
            };

            // Each settle iteration persists its own messages: the ledger is
            // per-iteration (the post-run batch below only persists the
            // remainder of THIS iteration's produced messages), and resetting
            // it makes a partial settle resumable — the next iteration starts
            // from a clean prefix instead of trusting a stale count.
            persist_ledger.reset();
            // A settle retry starts a fresh agent loop; `agent_end` from the
            // previous (failed/recovered) attempt must not keep the session in
            // the `is_settling()` state while this attempt is still producing
            // model/tool work.
            self.run_end_seen.store(false, Ordering::SeqCst);
            if std::env::var_os("PIR_DEBUG_RPC").is_some() {
                let _ = crate::coding_agent::output::write_stderr_line(
                    "[rpc-debug] entering agent loop",
                );
            }
            let mut result = agent_loop::run_with_options(
                deps,
                Context {
                    system_prompt: run_system_prompt.clone(),
                    messages,
                    // The model-facing loadout: active direct/model-only tools
                    // after loadout-hook rewrites, minus hidden declarations.
                    // `codemode`/`deferred` tools stay callable (registry) but
                    // are NOT declared here (upstream exposure semantics).
                    // MOVED: the loadout is per settle iteration and nothing
                    // reads it after this point, so the former `clone` (one
                    // deep copy of every tool definition per iteration, on the
                    // hot path) is now a move.
                    tools: Some(loadout.definitions),
                },
                Some(signal.clone()),
                loop_options,
            )
            .await;

            // A starting-message append failed inside the loop (the pre-loop
            // startup append used to propagate this directly): surface it as
            // the prompt failure, like the run-start storage error it is.
            if let Some(error) = preamble_failure
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .take()
            {
                return Err(error);
            }

            // An abort requested while the run was still starting (during the
            // compaction check or the `before_agent_start` handlers) stops it
            // before its first request — upstream `_handleAgentEvent` aborts
            // the agent on `agent_start` when an abort was requested meanwhile.
            // The run still settles with an aborted assistant message so the
            // transcript records the turn the user cancelled.
            if result.aborted && result.turns == 0 && result.new_messages.is_empty() {
                let aborted = AssistantMessage {
                    api: current_model.api.clone(),
                    provider: current_model.provider.clone(),
                    model: current_model.id.clone(),
                    stop_reason: StopReason::Aborted,
                    timestamp: pir_ai_types::util::now_ms(),
                    ..AssistantMessage::default()
                };
                result.terminal = aborted.clone();
                result.new_messages.push(Message::Assistant(aborted));
            }

            // Post-run context-overflow recovery (upstream
            // agent-session.ts:3003-3044): a context-overflow error terminal
            // or a recoverable length stop omits the failed attempt, compacts
            // once, and retries a single time per prompt. Ephemeral runs
            // recover on the in-memory context; session-backed runs persist
            // the WHOLE transcript (the failed attempt and its derived tool
            // results included) and then append context-edit omissions for the
            // pair before the durable recovery compaction, so the raw
            // transcript stays an internally consistent pair while the retry —
            // and every later prompt — rebuilds from the compacted projection
            // instead of re-overflowing on the full history.
            if !overflow_recovery_attempted && self.compaction_config().is_some() {
                // The trigger reads the THRESHOLD model (the routed model's
                // window under a virtual selection, matching the compaction
                // hook): the raw virtual entry's window 0 would fire the
                // durable compact-and-retry on every prompt. Upstream reads
                // `this.model` at overflow handling (agent-session.ts:3003-
                // 3044), so a mid-run `set_model` is reflected here too
                // (PIR-SDK-010).
                let threshold_model = self.threshold_model_for(&self.current_model());
                let terminal_overflow = pir_ai_types::util::is_context_overflow(
                    &result.terminal,
                    Some(threshold_model.context_window),
                );
                let recoverable_length = pir_ai_types::util::is_recoverable_length(
                    &result.terminal,
                    threshold_model.max_tokens,
                );
                if terminal_overflow || recoverable_length {
                    overflow_recovery_attempted = true;
                    // The failed attempt is "pending" when the transcript
                    // tail is the terminal assistant alone, or the terminal
                    // assistant followed only by the tool results derived from
                    // its tool calls. A length stop with tool calls appends
                    // its synthetic error results BEFORE the run ends (the
                    // finish-turn decision can end it right there), so
                    // checking only `messages.last()` missed exactly the
                    // length+tool-calls shape and left the persisted results
                    // without their assistant (#11227).
                    let failed_attempt_pending =
                        trailing_attempt_ordinals(&result.context.messages).is_some();
                    // M73: both branches key on `failed_attempt_pending`, not
                    // on `matches!(last, Assistant)`. A length stop with tool
                    // calls appends its synthetic "was not executed" results,
                    // so the tail is assistant + results: the old
                    // `last_is_assistant` test skipped recovery for exactly
                    // that shape (the shape whose durable pair #11227 is
                    // about).
                    if failed_attempt_pending && self.session.is_some() {
                        // Session-backed: fall through so the transcript
                        // below persists the whole run (including the failed
                        // attempt and its results), then the durable omission
                        // and overflow compaction run together.
                        overflow_session_retry = true;
                    } else if failed_attempt_pending {
                        // Ephemeral (no session): in-memory compact-and-retry.
                        // Overflow run bookkeeping (upstream
                        // `_runAutoCompaction("overflow")` session events).
                        let mut run = CompactionRunGuard::start(
                            Some(Arc::clone(&self.session_events)),
                            Some(Arc::clone(&self.compacting)),
                            "overflow",
                        );
                        let config = self.compaction_config().unwrap_or_default();
                        // Recovery basis: the failed trailing attempt is
                        // dropped before the cut (upstream
                        // `_omitRecoveryAttempt` + `prepareCompaction`). The
                        // attempt is the assistant AND every result derived
                        // from its calls, so the whole pair leaves the source
                        // (popping the assistant alone would leave orphan
                        // `toolResult`s in the context the retry reuses).
                        let mut recovery_source = (*result.context).clone();
                        if let Some(ordinals) = trailing_attempt_ordinals(&recovery_source.messages)
                        {
                            for index in ordinals.iter().rev() {
                                recovery_source.messages.remove(*index);
                            }
                        }
                        let focus = format!(
                            "Recover from a context-overflow error: {}",
                            result
                                .terminal
                                .error_message
                                .as_deref()
                                .unwrap_or("context overflow")
                        );
                        let refs: Vec<compaction::CutEntryRef<'_>> = recovery_source
                            .messages
                            .iter()
                            .map(compaction::CutEntryRef::from_message)
                            .collect();
                        let prepared = compaction::prepare_compaction_refs(
                            &refs,
                            &[] as &[compaction::PathEntryMeta],
                            &config,
                        );
                        if let Some(prepared) = prepared {
                            // `session_before_compact` (overflow): a handler
                            // may cancel or replace the recovery compaction,
                            // exactly like the manual/threshold paths.
                            let decision = super::compact::dispatch_before_compact(
                                super::compact::BeforeCompactDispatch {
                                    plugins: self.plugins.as_ref(),
                                    reason: "overflow",
                                    will_retry: true,
                                    custom_instructions: Some(focus.as_str()),
                                    preparation: &prepared,
                                    branch_entries: &[] as &[FileEntry],
                                    aborted: signal.is_aborted(),
                                },
                            )
                            .await;
                            let mut from_extension = false;
                            let compacted = match decision {
                                super::compact::BeforeCompactDecision::Cancel => {
                                    // Upstream: a handler cancel is an ABORT,
                                    // not a failure (no errorMessage);
                                    // end-then-failed.
                                    self.emit_session_event(SessionEvent::CompactionEnd {
                                        reason: "overflow",
                                        result: None,
                                        aborted: true,
                                        will_retry: false,
                                        error_message: None,
                                    });
                                    self.emit_compact_failed("overflow", None, true, false, None)
                                        .await;
                                    run.end_emitted();
                                    None
                                }
                                super::compact::BeforeCompactDecision::Replace(replacement) => {
                                    from_extension = true;
                                    Some(Ok(*replacement))
                                }
                                super::compact::BeforeCompactDecision::Proceed => {
                                    let retry_observer = self.summarization_retry_observer(
                                        super::events::SummarizationRetrySource::Compaction {
                                            reason: "overflow",
                                        },
                                    );
                                    Some(
                                        compaction::with_summarization_retry_policy(
                                            retry_observer,
                                            self.session_settings().agent_retry_policy(),
                                            Some(signal.clone()),
                                            compaction::compact_with_preparation_refs(
                                                prepared,
                                                &current_model,
                                                self.complete_fn_session_scoped(),
                                                Some(focus.as_str()),
                                            ),
                                        )
                                        .await,
                                    )
                                }
                            };
                            if let Some(compacted) = compacted {
                                match compacted {
                                    Ok(compacted) => {
                                        let rebuilt = compaction::rebuilt_context(
                                            &recovery_source,
                                            &compacted,
                                        );
                                        let estimated_tokens_after =
                                            compaction::estimate_context_tokens(&rebuilt.messages)
                                                .tokens;
                                        // The retry decision rides
                                        // `willRetry` (upstream 3205); the wire
                                        // result now exists for the in-memory
                                        // recovery too.
                                        self.emit_session_event(SessionEvent::CompactionEnd {
                                            reason: "overflow",
                                            result: Some(super::compact::compaction_result_wire(
                                                &compacted,
                                                estimated_tokens_after,
                                            )),
                                            aborted: false,
                                            will_retry: true,
                                            error_message: None,
                                        });
                                        run.end_emitted();
                                        // The retry's preamble was consumed by
                                        // the failed attempt; make the rebuilt
                                        // (compacted) context the new
                                        // ephemeral history so the user prompt
                                        // and summary are not lost.
                                        *self
                                            .history
                                            .write()
                                            .unwrap_or_else(std::sync::PoisonError::into_inner) =
                                            Arc::new(rebuilt.messages.clone());
                                        recovery_context = Some(rebuilt);
                                        continue;
                                    }
                                    Err(error) => {
                                        // End first, failed second (upstream
                                        // catch order, agent-session.ts:
                                        // 3276-3295).
                                        let aborted = signal.is_aborted();
                                        let error_message = if aborted {
                                            None
                                        } else {
                                            Some(format!(
                                                "Context overflow recovery failed: {error}"
                                            ))
                                        };
                                        self.emit_session_event(SessionEvent::CompactionEnd {
                                            reason: "overflow",
                                            result: None,
                                            aborted,
                                            will_retry: false,
                                            error_message: error_message.clone(),
                                        });
                                        self.emit_compact_failed(
                                            "overflow",
                                            error_message,
                                            aborted,
                                            from_extension,
                                            None,
                                        )
                                        .await;
                                        run.end_emitted();
                                    }
                                }
                            }
                        } else {
                            // Upstream returns before `started` when there is
                            // nothing to summarize: no end/failed pair is owed.
                            run.end_emitted();
                        }
                    }
                }
            }

            // P10: a routed run keeps the PHYSICAL identity on its produced
            // messages — the provider/model its stream named — because that is
            // what upstream persists (`agent-session.ts:614-637`: responses
            // name physical models; the virtual SELECTION is recorded
            // separately as a `model_change` entry, appended below). The
            // former virtual-identity stamp made every replayed assistant look
            // like it came from another model, so `transform_messages`'
            // `is_same_model` dropped its signed thinking on the very next
            // turn — losing Anthropic thinking-cache replays and
            // OpenAI-Responses encrypted reasoning on exactly the routed runs.
            let routed = routed_registration
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .clone();
            if let Some(registration) = &routed {
                // Persist the registration on the branch (upstream persists
                // virtual-model router state in prepareRequest), so resume
                // keeps the selection routable.
                self.persist_virtual_model_state(registration).await;
            }
            // Persist EVERY message the run produced — intermediate assistant
            // (toolCall) messages included, in append order. The per-message
            // sink above already handled the leading PREFIX of them during the
            // run (upstream agent-session.ts:1144-1163), so this batch only
            // covers the remainder (normally none).
            // INVARIANT (moved, not cloned): the produced messages MOVE out of
            // the run result. Every later consumer takes owned messages
            // (session append, ephemeral history extend, the durable-transcript
            // retry), and `result.new_messages` has no remaining reader — the
            // settle boundary reads `result.context`/`result.terminal` (narrowed
            // signatures below) and the run result itself is not returned to
            // the caller.
            let produced = std::mem::take(&mut result.new_messages);
            // The failed overflow/length attempt and every tool result derived
            // from its tool calls, as ORDINALS into `produced` (the same
            // ordinals the persistence ledger keys). They stay in the raw
            // transcript (persisting the assistant and its results together is
            // what keeps the durable pair consistent); the durable omission
            // below appends `replacement: null` context edits for all of them
            // so neither side is model-visible. Upstream `_omitRecoveryAttempt`
            // pairs them by tool-call id the same way (#11227).
            let omission_ordinals = if overflow_session_retry {
                let target = trailing_attempt_ordinals(&produced);
                if target.is_none() {
                    // The produced list does not end with the failed attempt
                    // (should not happen: the recovery gate checked the same
                    // tail on the context). Recover without an omission rather
                    // than editing an unrelated entry; the persisted pair is
                    // still internally consistent.
                    crate::ext_diag!(
                        "[session] overflow recovery found no trailing attempt to omit"
                    );
                }
                target
            } else {
                None
            };
            let omitted_ordinals: std::collections::BTreeSet<usize> =
                omission_ordinals.iter().flatten().copied().collect();
            // Every PERSISTED assistant message contributes its usage (the
            // omitted failed attempt — an error/length terminal — is not part
            // of the model-visible transcript).
            let produced_tokens: u64 = produced
                .iter()
                .enumerate()
                .filter(|(ordinal, _)| !omitted_ordinals.contains(ordinal))
                .filter_map(|(_, message)| match message {
                    Message::Assistant(assistant) => Some(assistant.usage.total_tokens),
                    _ => None,
                })
                .sum();
            match &self.session {
                Some(session) => {
                    // The dispatch is skipped when NEITHER a plugin handler nor
                    // a session-event subscriber wants THIS message: the
                    // message then moves into storage (no clone) and no wire
                    // payload is built. The subscriber question is asked per
                    // message so a TUI-only host materializes user entries but
                    // never the assistant/toolResult tail it already rendered.
                    let dispatch_entry_appended_to_plugins = self
                        .plugins
                        .as_ref()
                        .is_some_and(|plugins| plugins.has_handlers("entry_appended"));
                    // Append everything under the storage lock, then dispatch
                    // the `entry_appended` events after the guard is dropped
                    // (a slow JS handler must not hold the storage lock).
                    //
                    // The JSONL write is blocking file I/O, so the batch runs
                    // on the blocking pool: the storage lock is acquired there
                    // (`blocking_lock`) and the async task never holds it
                    // across the write. One blocking task appends the whole
                    // tail, preserving the previous single-lock batch order.
                    let appended: Vec<(String, JsonValue, bool)> = {
                        let mut to_append = Vec::new();
                        // Skip exactly the messages the sink already handled
                        // (per-ordinal identity: a failed append leaves its
                        // ordinal — and the whole tail — for this loop, in
                        // produced order). The wire message is built only
                        // when an `entry_appended` consumer wants it, BEFORE
                        // the message moves into the append batch (the JSON
                        // is needed after the write; building it here
                        // replaces a clone of the whole message).
                        let mut dispatch_messages: Vec<Option<(JsonValue, bool)>> = Vec::new();
                        let mut pending_ordinals = Vec::new();
                        for (ordinal, message) in produced.into_iter().enumerate() {
                            if persist_ledger.is_handled(ordinal) {
                                continue;
                            }
                            let wants_subscriber = self.wants_entry_appended(&message);
                            if dispatch_entry_appended_to_plugins || wants_subscriber {
                                dispatch_messages
                                    .push(Some((message_json(&message), wants_subscriber)));
                            } else {
                                dispatch_messages.push(None);
                            }
                            pending_ordinals.push(ordinal);
                            to_append.push(message);
                        }
                        if to_append.is_empty() {
                            Vec::new()
                        } else {
                            // P2-01: the batch is a run-scoped write exactly
                            // like the sink. Without the identity check a
                            // sink failure (or its poison barrier) followed
                            // by a storage swap would replay the old run's
                            // unhandled tail into the replacement transcript.
                            let expected_session_id = persist_ledger.run_session_id();
                            let batch_result = super::settle::append_messages_if_session(
                                session,
                                expected_session_id.as_deref(),
                                to_append,
                            )
                            .await;
                            let entry_ids = match batch_result {
                                Ok(Some(entry_ids)) => entry_ids,
                                Ok(None) => {
                                    tracing::debug!(
                                        expected_session_id =
                                            expected_session_id.as_deref().unwrap_or("<unknown>"),
                                        "dropped the post-run persistence batch after the \
                                         session storage was swapped"
                                    );
                                    // The replacement must not receive the
                                    // old run's tail; nothing was written, so
                                    // there is no entry to dispatch either.
                                    Vec::new()
                                }
                                Err(error) => {
                                    // M1: the overflow/length attempt may
                                    // ALREADY be in storage — the per-message
                                    // sink persists each message at its own
                                    // `message_end`, and this batch only
                                    // covers the unhandled remainder. Bubbling
                                    // the failure up without the omission
                                    // would leave exactly the durable orphan
                                    // pair #11227 is about (an assistant whose
                                    // calls have no model-visible results, or
                                    // the reverse), so the omission runs over
                                    // whatever the ledger already committed
                                    // before the error surfaces.
                                    if let Some(ordinals) = &omission_ordinals {
                                        omit_recovery_attempt_entries(
                                            session,
                                            &persist_ledger,
                                            ordinals,
                                        )
                                        .await;
                                    }
                                    return Err(error);
                                }
                            };
                            // The recovery omission resolves its targets by
                            // ordinal; record the ids this batch persisted
                            // (the sink records its own committed appends).
                            for (ordinal, entry_id) in pending_ordinals.iter().zip(&entry_ids) {
                                persist_ledger.record_entry(*ordinal, entry_id);
                            }
                            entry_ids
                                .into_iter()
                                .zip(dispatch_messages)
                                .filter_map(|(entry_id, dispatch)| {
                                    dispatch.map(|(message, wants_subscriber)| {
                                        (entry_id, message, wants_subscriber)
                                    })
                                })
                                .collect()
                        }
                    };
                    for (entry_id, message_wire, wants_subscriber) in appended {
                        // One wire payload per entry: the plugin dispatch
                        // and the session-level event share the same
                        // upstream `SessionEntry` shape. The tree is built
                        // once; the plugin face borrows it and the session
                        // event takes the SAME `entry` back out, so a
                        // consumer pair never deep-clones the message.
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
                        if dispatch_entry_appended_to_plugins {
                            if let Some(plugins) = &self.plugins {
                                emit_plugin_event_in_place(plugins, "entry_appended", &mut payload)
                                    .await;
                            }
                        }
                        if wants_subscriber {
                            let entry = payload
                                .as_object_mut()
                                .and_then(|payload| payload.remove("entry"))
                                .unwrap_or(JsonValue::Null);
                            self.emit_session_event(SessionEvent::EntryAppended { entry });
                        }
                    }
                }
                None => {
                    let mut history = self
                        .history
                        .write()
                        .unwrap_or_else(std::sync::PoisonError::into_inner);
                    let slot = Arc::make_mut(&mut *history);
                    // The starting messages the loop appended (finalized by
                    // their `message_end`) precede this run's produced
                    // messages, and only the FIRST settle iteration carries
                    // them.
                    slot.extend(result.preamble.iter().cloned());
                    slot.extend(produced);
                    // The prompt-start trim above is the announcement point;
                    // re-trimming here would report a SECOND drop for one run
                    // and put the announce call outside the `None` arm.
                }
            }
            // P10: record the VIRTUAL selection on the branch, separately from
            // the responses (upstream `_recordSelection`, agent-session.ts:625-638).
            // Responses can only name the physical model that answered, so
            // without this entry a resume would restore the physical model and
            // silently drop the virtual selection. pir's
            // `get_session_context_settings` resolves the branch tail
            // last-entry-wins (upstream `getBranchSelection` instead prefers a
            // virtual `model_change` that precedes the response), so the entry
            // is appended AFTER the turn's messages: that is what makes the
            // virtual selection win on the next read without changing the
            // shared projection.
            if let Some(registration) = &routed {
                let run_session_id = persist_ledger.run_session_id();
                self.record_virtual_selection(
                    &registration.provider,
                    &registration.id,
                    run_session_id.as_deref(),
                )
                .await;
            }
            self.turns.fetch_add(result.turns, Ordering::SeqCst);
            self.tokens.fetch_add(produced_tokens, Ordering::SeqCst);

            // Session-backed overflow recovery (upstream `_runAutoCompaction
            // ("overflow")`): persist the recovery compaction as a session
            // entry so the retry — and every later prompt — rebuilds from the
            // compacted projection. The one-attempt guard
            // (`overflow_recovery_attempted`) still bounds this to a single
            // compact-and-retry per prompt.
            if overflow_session_retry {
                overflow_session_retry = false;
                if let Some(session) = &self.session {
                    // Persist the recovery omission FIRST (upstream
                    // `_omitRecoveryAttempt` runs before the overflow
                    // compaction): the failed assistant and every tool result
                    // derived from its calls already entered storage above, so
                    // a pair of context edits removes both from the projection
                    // before the compaction cut is chosen. Persisting only the
                    // assistant was the #11227 orphan-tool-result bug.
                    if let Some(ordinals) = &omission_ordinals {
                        omit_recovery_attempt_entries(session, &persist_ledger, ordinals).await;
                    }
                    let config = self.compaction_config().unwrap_or_default();
                    // Overflow run bookkeeping (upstream
                    // `_runAutoCompaction("overflow")` session events:
                    // `compaction_start` before the run, `compaction_end`
                    // with the wire result / errorMessage on every exit).
                    let mut run = CompactionRunGuard::start(
                        Some(Arc::clone(&self.session_events)),
                        Some(Arc::clone(&self.compacting)),
                        "overflow",
                    );
                    // Cut entries over the FRESH projection: it now includes
                    // the persisted run messages (the failed attempt and its
                    // results were context-edited out above), so
                    // `first_kept_entry_id` lands on a real storage entry id.
                    // The overflow recovery summarizes the FRESH session
                    // projection (it now includes the persisted run messages,
                    // so `first_kept_entry_id` lands on a real storage entry
                    // id). The widen + projection + branch walk are blocking
                    // work over a transcript-sized file, so they run on the
                    // blocking pool under one `blocking_lock` (the same
                    // sequence, without parking a runtime worker or holding
                    // the async session lock across it).
                    let (projection, branch) = project_session_off_thread(session).await?;
                    let mut from_extension = false;
                    let compacted = {
                        let metas =
                            compaction::ProjectionEntryMeta::from_projection(&projection.entries);
                        let refs = compaction::projection_cut_refs(&metas, &projection.messages);
                        match compaction::prepare_compaction_refs(&refs, &branch, &config) {
                            Some(preparation) => {
                                // `session_before_compact` (overflow): a
                                // handler may cancel or replace the recovery
                                // compaction, exactly like the manual/threshold
                                // paths (upstream agent-session.ts:3184-3204).
                                let branch_entries =
                                    if self.plugins.as_ref().is_some_and(|plugins| {
                                        plugins.has_handlers("session_before_compact")
                                    }) {
                                        session
                                            .lock()
                                            .await
                                            .branch_entries(None)
                                            .unwrap_or_default()
                                    } else {
                                        Vec::new()
                                    };
                                let decision = super::compact::dispatch_before_compact(
                                    super::compact::BeforeCompactDispatch {
                                        plugins: self.plugins.as_ref(),
                                        reason: "overflow",
                                        will_retry: true,
                                        custom_instructions: None,
                                        preparation: &preparation,
                                        branch_entries: &branch_entries,
                                        aborted: signal.is_aborted(),
                                    },
                                )
                                .await;
                                match decision {
                                    super::compact::BeforeCompactDecision::Cancel => {
                                        // Upstream: a handler cancel is an
                                        // ABORT, not a failure (no
                                        // errorMessage); end-then-failed.
                                        self.emit_session_event(SessionEvent::CompactionEnd {
                                            reason: "overflow",
                                            result: None,
                                            aborted: true,
                                            will_retry: false,
                                            error_message: None,
                                        });
                                        self.emit_compact_failed(
                                            "overflow", None, true, false, None,
                                        )
                                        .await;
                                        run.end_emitted();
                                        None
                                    }
                                    super::compact::BeforeCompactDecision::Replace(replacement) => {
                                        from_extension = true;
                                        Some(Ok(*replacement))
                                    }
                                    super::compact::BeforeCompactDecision::Proceed => {
                                        let retry_observer = self.summarization_retry_observer(
                                            super::events::SummarizationRetrySource::Compaction {
                                                reason: "overflow",
                                            },
                                        );
                                        Some(
                                            compaction::with_summarization_retry_policy(
                                                retry_observer,
                                                self.session_settings().agent_retry_policy(),
                                                Some(signal.clone()),
                                                compaction::compact_with_preparation_refs(
                                                    preparation,
                                                    &current_model,
                                                    self.complete_fn_session_scoped(),
                                                    None,
                                                ),
                                            )
                                            .await,
                                        )
                                    }
                                }
                            }
                            None => {
                                Some(Err("compaction found no messages to summarize".to_string()))
                            }
                        }
                    };
                    match compacted {
                        Some(Ok(compacted)) => {
                            // The compaction append builds the current system
                            // message from the whole projection and fsyncs the
                            // first write: run it on the blocking pool (the
                            // async session lock is acquired inside the
                            // blocking task).
                            // P2-03: the recovery compaction is a run-scoped
                            // write, so it re-checks the identity bound at
                            // run start. A swap during summarization must not
                            // write the outgoing transcript's cut
                            // (`firstKeptEntryId`) into the replacement.
                            let expected_run_session_id = persist_ledger.run_session_id();
                            let appended_entry_id =
                                match super::settle::append_compaction_if_session(
                                    super::settle::CompactionAppend {
                                        session,
                                        expected_session_id: expected_run_session_id.as_deref(),
                                        summary: compacted.summary.clone(),
                                        first_kept_entry_id: compacted.first_kept_entry_id.clone(),
                                        tokens_before: compacted.tokens_before,
                                        details: Some(compaction_details(&compacted)),
                                        usage: Some(compacted.usage),
                                        from_hook: from_extension,
                                    },
                                )
                                .await
                                {
                                    Ok(Some(entry_id)) => entry_id,
                                    Ok(None) => {
                                        // The slot moved to another session
                                        // while the recovery compaction was
                                        // being generated: do not append it,
                                        // do not build a retry context from
                                        // the replacement, and settle on the
                                        // original overflow terminal.
                                        tracing::debug!(
                                            expected_session_id = expected_run_session_id
                                                .as_deref()
                                                .unwrap_or("<unknown>"),
                                            "dropped the overflow recovery compaction after the \
                                             session storage was swapped"
                                        );
                                        let aborted = signal.is_aborted();
                                        let error_message = if aborted {
                                            None
                                        } else {
                                            Some(
                                                "Context overflow recovery failed: the session \
                                                 storage was replaced"
                                                    .to_owned(),
                                            )
                                        };
                                        self.emit_session_event(SessionEvent::CompactionEnd {
                                            reason: "overflow",
                                            result: None,
                                            aborted,
                                            will_retry: false,
                                            error_message: error_message.clone(),
                                        });
                                        self.emit_compact_failed(
                                            "overflow",
                                            error_message,
                                            aborted,
                                            from_extension,
                                            None,
                                        )
                                        .await;
                                        run.end_emitted();
                                        break 'settle result;
                                    }
                                    Err(error) => {
                                        // Storage did not take the recovery
                                        // compaction: nothing was cut, the failed
                                        // attempt and its omission edits stay as
                                        // persisted, and the retry context is
                                        // never built. Upstream
                                        // `_runAutoCompaction` catches the thrown
                                        // append, emits end-then-failed, returns
                                        // false (no retry) and lets the prompt
                                        // settle on the overflow terminal — do the
                                        // same instead of aborting the prompt with
                                        // the storage error.
                                        let aborted = signal.is_aborted();
                                        let error_message = if aborted {
                                            None
                                        } else {
                                            Some(format!(
                                                "Context overflow recovery failed: {error}"
                                            ))
                                        };
                                        crate::ext_diag!(
                                        "[session] overflow compaction persistence failed: {error}"
                                    );
                                        self.emit_session_event(SessionEvent::CompactionEnd {
                                            reason: "overflow",
                                            result: None,
                                            aborted,
                                            will_retry: false,
                                            error_message: error_message.clone(),
                                        });
                                        self.emit_compact_failed(
                                            "overflow",
                                            error_message,
                                            aborted,
                                            from_extension,
                                            None,
                                        )
                                        .await;
                                        run.end_emitted();
                                        break 'settle result;
                                    }
                                };
                            // The retry context is rebuilt FROM the session
                            // projection (the durable compacted state), never
                            // from the in-memory cut. D6: the projection runs
                            // on the blocking pool instead of a runtime worker
                            // under the async session lock.
                            let messages = project_session_messages_off_thread(session).await?;
                            let estimated_tokens_after =
                                compaction::estimate_context_tokens(&messages).tokens;
                            if let Some(plugins) = &self.plugins {
                                // The full `CompactionResult` for the JS
                                // `ctx.compact({ onComplete })` settler
                                // (`payload.compaction ?? payload.result`);
                                // onError is already complete. The upstream
                                // `compactionEntry` (the persisted entry)
                                // rides alongside it.
                                let mut payload = serde_json::json!({
                                    "type": "session_compact",
                                    "reason": "overflow",
                                    "willRetry": true,
                                    "fromExtension": from_extension,
                                    "compaction": compaction_result_wire(
                                        &compacted,
                                        estimated_tokens_after,
                                    ),
                                });
                                if let Some(entry) = super::compact::compaction_entry_wire(
                                    Some(session),
                                    Some(&appended_entry_id),
                                )
                                .await
                                {
                                    payload["compactionEntry"] = entry;
                                }
                                emit_plugin_event(plugins, "session_compact", payload).await;
                            }
                            self.emit_session_event(SessionEvent::CompactionEnd {
                                reason: "overflow",
                                result: Some(compaction_result_wire(
                                    &compacted,
                                    estimated_tokens_after,
                                )),
                                aborted: false,
                                will_retry: true,
                                error_message: None,
                            });
                            run.end_emitted();
                            recovery_context = Some(Context {
                                system_prompt: run_system_prompt.clone(),
                                messages,
                                tools: None,
                            });
                            continue;
                        }
                        Some(Err(error)) => {
                            // Upstream `_runAutoCompaction("overflow")` catch:
                            // a user abort is the normal aborted outcome (no
                            // errorMessage); every other failure carries the
                            // `Context overflow recovery failed: …` text.
                            // End first, failed second (agent-session.ts:
                            // 3276-3295).
                            let aborted = signal.is_aborted();
                            let error_message = if aborted {
                                None
                            } else {
                                Some(format!("Context overflow recovery failed: {error}"))
                            };
                            self.emit_session_event(SessionEvent::CompactionEnd {
                                reason: "overflow",
                                result: None,
                                aborted,
                                will_retry: false,
                                error_message: error_message.clone(),
                            });
                            self.emit_compact_failed(
                                "overflow",
                                error_message,
                                aborted,
                                from_extension,
                                None,
                            )
                            .await;
                            run.end_emitted();
                        }
                        // Handler cancel: already emitted end-then-failed.
                        None => {}
                    }
                }
            }

            // Refresh the ctx facade with the post-run state (usage counters,
            // message list) so settlement handlers observe up-to-date data.
            let post_run_model = self.current_model();
            self.push_session_context(&post_run_model).await;

            // Surface extension side effects (notifications/status) captured
            // during the run and apply the actionable ones (session name,
            // model, thinking level, compaction requests, steer/followUp
            // queues, custom entries, labels, active-tools override).
            if self.plugins.is_some() {
                self.apply_extension_notifications().await;
            }

            // Extension command-context actions (upstream print/rpc
            // `commandContextActions`): apply the actions recorded by THIS
            // session — covering every AgentSession-backed host (TUI / RPC /
            // server / SDK), including host command dispatches made while
            // idle, which wait for the next settle to be applied.
            // Native plugins record the same actions through
            // `SessionService` (no JS runtime required), so a plugin-only
            // session must drain too.
            if self.extensions.is_some() || self.plugins.is_some() {
                for (action, outcome) in self.apply_session_command_actions().await {
                    if let Err(error) = outcome {
                        crate::ext_diag!("[ext] command action {action:?} failed: {error}");
                    }
                }
            }

            // `agent_before_settle` boundary: handlers may append entries and
            // force one more provider request (upstream runner/agent-session
            // BoundaryState semantics).
            //
            // An aborted run never reaches the boundary. Upstream's settle
            // loop leaves BEFORE `_runBeforeSettleBoundary` whenever the run's
            // abort was requested (`agent-session.ts:1900-1907`:
            // `if (this._agentRunAbortRequested || !(await
            // this._runBeforeSettleBoundary())) break;`), so a cancelled turn
            // dispatches no `agent_before_settle`, never honors its
            // `continue`, and never re-enters the loop (measured on pi 1.4.0:
            // the hook sequence ends `turn_end, agent_end,
            // agent_settled{aborted:true}` with zero boundary calls). All
            // three abort witnesses are OR'd because each covers a different
            // point the request can land: `result.aborted` is the loop's
            // terminal read of the run signal, `signal.is_aborted()` catches a
            // request that landed after that terminal was computed, and the
            // session flag is what `abort()` records while the run is claimed
            // (upstream `_agentRunAbortRequested`).
            let abort_requested = result.aborted
                || signal.is_aborted()
                || self.run_abort_requested.load(Ordering::SeqCst);
            let continue_requested = if abort_requested {
                false
            } else {
                match &self.plugins {
                    Some(plugins) if plugins.has_handlers("agent_before_settle") => {
                        // Only the context and the terminal message are read by
                        // the boundary hook; the run result's produced messages
                        // moved into `produced` above already.
                        let run_session_id = persist_ledger.run_session_id();
                        self.dispatch_agent_before_settle(
                            plugins,
                            &result.context,
                            &result.terminal,
                            run_session_id.as_deref(),
                        )
                        .await
                    }
                    _ => false,
                }
            };
            if continue_requested && settle_iterations < AGENT_BEFORE_SETTLE_CONTINUATION_CAP {
                continue;
            }
            if continue_requested {
                crate::ext_diag!("[ext] agent_before_settle continuation cap reached; settling");
            }
            break 'settle result;
        };

        // The run's agent loop reached its terminal result: no further model
        // request will be issued (the `agent_before_settle` continuation is
        // inside the loop) — only the post-run settlement work below remains.
        // Publish that transition so a manual `compact()` arriving now waits
        // for the run's claim to release instead of rejecting as if the agent
        // were still streaming (upstream's idle boundary: `_emitAgentSettled`
        // clears `_isAgentRunActive` before emitting `agent_settled`).
        guard.mark_settling();
        // Late background completions: a completion that lands from now on is
        // persisted but not queued. The enqueue gate was closed by
        // `mark_settling` BEFORE this drain, so a completion that read a stale
        // non-settling flag cannot slip a frame in after the drain (the
        // check-and-send and the close-and-drain are one mutex-ordered
        // transition). Frames already queued by a completion that beat the
        // gate belong to the transcript as their `backgroundToolResult` entry
        // — the loop has no poll left, so a queued frame would be injected
        // into the NEXT prompt on top of the entry's projection (the same
        // completion delivered twice). Drop them here; a store-less session
        // keeps them, because the frame is its only durable surface.
        if self.session.is_some() {
            let dropped = self.background_follow_up_inbox.drain_all().await.len();
            if dropped > 0 {
                tracing::debug!(
                    dropped,
                    "dropped settled-run background frames (already persisted)"
                );
            }
        }

        // Cache warming (upstream `cacheWarming`): at most one warm request
        // per settled run, never on error/abort, and the warm request
        // bypasses the agent loop (no recursion). Both modes spawn a DETACHED
        // bounded task — settling never waits on warming (upstream arms an
        // unref'd timer) — aborted by the next run's startup (run_prompt
        // aborts the registered warm signal) so a warm never overlaps the
        // next streaming request.
        self.maybe_warm_cache(&result.terminal, &signal, run_system_prompt)
            .await;

        // Deferred bash-execution records (upstream `_flushPendingBashMessages`).
        self.flush_pending_bash_records().await;

        if let Some(plugins) = &self.plugins {
            if plugins.has_handlers("agent_settled") {
                emit_plugin_event(
                    plugins,
                    "agent_settled",
                    serde_json::json!({
                        "type": "agent_settled",
                        "aborted": result.aborted,
                    }),
                )
                .await;
            }
        }
        // Session-level `agent_settled` (upstream `_emitAgentSettled`,
        // agent-session.ts:1085): emitted after the plugin dispatch so
        // session-event subscribers observe the same terminal settlement on
        // the success path as on the failed-run path above.
        self.emit_session_event(SessionEvent::AgentSettled {
            aborted: result.aborted,
        });

        // RSS-B: park this run's final transcript as the next prompt's
        // projection snapshot. The move-in is conditional on append-only /
        // message-count validation (R3: O(delta) when `park_token` carries the
        // prompt-start extend's proof); on any mismatch the next prompt pays
        // one full projection and starts a fresh snapshot.
        let run_session_id = persist_ledger.run_session_id();
        self.park_completed_projection(
            &mut result,
            run_start_leaf.as_deref(),
            run_session_id.as_deref(),
            park_token.as_ref(),
        )
        .await;

        // Queued steering/follow-up messages live in the inbox consumer task
        // (`Inbox`); they survive this function and are polled by the next
        // run, on every exit path.
        Ok(result.terminal)
    }
}
