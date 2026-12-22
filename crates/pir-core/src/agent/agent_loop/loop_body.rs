use super::*;

pub(crate) async fn run_with_options_in_span_inner(
    deps: LoopDeps,
    mut context: Context,
    signal: Option<AbortSignal>,
    mut options: LoopOptions,
) -> Arc<LoopResult> {
    // Origin for the first-request/first-event timing lines (`PI_TIMING=1`).
    let run_started_at = crate::config::timings::start_phase();
    if context.tools.is_none() {
        let mut definitions = deps
            .tools
            .iter()
            .map(|tool| Tool {
                name: tool.name().to_string(),
                description: tool.description().to_string(),
                parameters: tool
                    .parameters()
                    .unwrap_or_else(|| serde_json::json!({"type": "object"})),
                // Upstream fcff255b0: each tool declares its own constraint
                // (`constrainedSampling`); only read/bash/edit/write prefer
                // strict JSON-schema sampling, every other tool is
                // unconstrained. Providers without support ignore the hint.
                constrained_sampling: tool.constrained_sampling(),
            })
            .collect::<Vec<_>>();
        definitions.sort_by(|left, right| left.name.cmp(&right.name));
        context.tools = Some(definitions);
    }
    // The run's transcript lives behind ONE shared handle for the whole run:
    // every handoff (hooks, the provider request, the event payloads, the
    // result) is a refcount bump, and every mutation clones only when another
    // handle is still alive (`Arc::make_mut`) - the former shape deep-cloned
    // the whole context at each handoff.
    let mut context: Arc<Context> = Arc::new(context);
    emit_lazy(&options.events, || AgentEvent::AgentStart {
        context: Arc::clone(&context),
    });
    emit_extension(
        &deps,
        "agent_start",
        serde_json::json!({ "type": "agent_start" }),
    )
    .await;

    // Initial-message lifecycle (upstream `runAgentLoop`, agent-loop.ts:126-131:
    // `agent_start` → `turn_start` → each initial message's `message_start` /
    // `message_end`). Both faces observe the pair, and the extension
    // `message_end` replacement is applied BEFORE the message enters the
    // context and storage — for `PreambleMessage::append` entries this is what
    // makes the replacement the first request's and the durable transcript's
    // message. The first `turn_start` is emitted here (rather than in the
    // loop's first iteration) so an abort requested while the run was starting
    // still records its prompt, exactly like upstream's initial messages.
    let mut first_turn_start_emitted = false;
    let mut preamble_failed = false;
    let mut finalized_preamble: Vec<Message> = Vec::new();
    // Every starting message of THIS run, announce-only (`preamble_messages`)
    // and appended (`preamble`) alike, after any `message_end` replacement.
    // Upstream `runAgentLoop` seeds `newMessages` with these
    // (agent-loop.ts:119-122) and `agent_end` carries that list
    // (agent-loop.ts:329), so the extension payload is starting messages +
    // produced messages; `LoopResult::new_messages` keeps its produced-only
    // contract.
    let mut starting_messages: Vec<Message> = Vec::new();
    let mut preamble = std::mem::take(&mut options.preamble);
    preamble.extend(
        std::mem::take(&mut options.preamble_messages)
            .into_iter()
            .map(|message| PreambleMessage {
                message,
                wire: None,
                append: false,
                persist: None,
            }),
    );
    if !preamble.is_empty() {
        emit_lazy(&options.events, || AgentEvent::TurnStart {
            turn: 1,
            context: Arc::clone(&context),
        });
        emit_extension(
            &deps,
            "turn_start",
            serde_json::json!({
                "type": "turn_start",
                "turnIndex": 0,
                "timestamp": pir_ai_types::util::now_ms(),
            }),
        )
        .await;
        first_turn_start_emitted = true;
        for entry in preamble {
            let appended = entry.append;
            match apply_preamble_message(&deps, &options, entry, &mut context).await {
                Ok(finalized) => {
                    if appended {
                        finalized_preamble.push(finalized.clone());
                    }
                    starting_messages.push(finalized);
                }
                Err(error) => {
                    // A starting message that could not be stored fails the
                    // run BEFORE the first provider request (the caller
                    // receives the same error through its persistence sink).
                    crate::ext_diag!("[session] starting-message persistence failed: {error}");
                    preamble_failed = true;
                    break;
                }
            }
        }
    }

    // Runtime request state: replaceable per request by `prepare_request`
    // (upstream replaces `config.model` / `config.reasoning` the same way).
    let mut current_model = deps.model.clone();
    let mut current_thinking = deps.thinking_level;

    // Nested tool-call state (upstream `NestedToolCallRunner`): one shared
    // scope per run; events flow to the extension runtime and the event
    // handler with `parentToolCallId` attached.
    let mut deps = deps;
    let hooks: Option<Arc<ToolHooks>> = deps.hooks.take();
    // The extension/plugin faces observe the per-call contracts at their
    // upstream timings inside the scheduler (`tool_call` after validation and
    // before execution, `tool_result` after the tool/after-hook and before
    // that call's `tool_execution_end`), so install them once on the run's
    // scheduler before the nested state clones it.
    if deps.extensions.is_some() || deps.plugin_events.is_some() {
        let faces = crate::agent::tool_execution::ToolEventFaces::new(
            deps.extensions.clone(),
            deps.plugin_events.clone(),
        );
        if faces.enabled() {
            deps.scheduler = deps.scheduler.clone().with_tool_event_faces(faces);
        }
    }
    // Lazy active-tool schemas for the `message_end_repair` seam: ONE lazy
    // view per run, cloned (refcount bump) into every assistant message's
    // context. The name/schema map materializes only if the hook reads
    // `active_tools`, and then only once per run — the former shape rebuilt
    // it (one name clone + one full JSON-schema clone per registered tool)
    // for every assistant message, including messages the repair leaves
    // untouched. `None` without a hook, so that path clones nothing.
    let repair_active_tools = deps
        .message_end_repair
        .as_ref()
        .map(|_| ActiveToolSchemas::new(Arc::clone(&deps.tools)));
    let turn_counter = Arc::new(AtomicUsize::new(0));
    let nested_sink = nested_event_sink(
        &options.events,
        &deps.extensions,
        &deps.plugin_events,
        &turn_counter,
    );
    let nested = NestedShared::new(NestedSharedConfig {
        registry: Arc::clone(&deps.tools),
        scheduler: deps.scheduler.clone(),
        hooks: hooks.clone(),
        extensions: deps.extensions.clone(),
        cwd: deps.cwd.clone(),
        signal: signal.clone(),
        sequential: deps.scheduler.mode()
            == crate::agent::tool_batch::ToolExecutionMode::Sequential,
        sink: nested_sink,
        session_env: deps.session_env.clone(),
        callable: deps.nested_callable.clone(),
    });
    // The shared state starts inert (JS-only nested routing, no reach wait).
    // This is the run host's one install of the unified plugin host and the
    // MCP reach hook; `configure_plugins` is first-set-wins, and no tool has
    // run yet, so every nested `ctx.executeTool` below sees both seams.
    nested.configure_plugins(deps.plugin_events.clone(), deps.tool_call_wait.clone());
    // Nested tools announce their live partials on the same host event stream
    // as model-issued calls (upstream routes every tool `onUpdate` through
    // the agent event sink), attributed to the immediate caller.
    nested.configure_host_events(options.events.clone(), Arc::clone(&turn_counter));

    let mut tool_results = Vec::new();
    // Shared so a per-turn `finish_turn` snapshot is a refcount bump (the
    // former shape deep-cloned the run's whole produced list every turn).
    let mut new_messages: Arc<Vec<Message>> = Arc::new(Vec::new());
    let mut turns = 0usize;
    let mut terminal = AssistantMessage::default();
    // Run-level agent retry state (upstream `AgentSession._retryAttempt`):
    // the counter persists across turns and is reset by a successful
    // assistant response, so the budget is not silently refreshed per turn.
    // `auto_retry_*` and `agent_end.willRetry` read this SAME state.
    let mut retry_attempt: u32 = 0;
    // The structural verdict of the LAST finalized attempt: kept beside the
    // retry counter so the run's `will_retry` is computed from the same loop
    // state that decided (or refused) a re-issue.
    let mut last_turn_retry_class: Option<pir_ai_types::error::TurnRetryClass> = None;
    // Queue-poll discipline (upstream agent-loop.ts:176,201,295): the
    // steering queue is polled at most once per model request. A delivery
    // made after a completed turn is carried into the next request instead of
    // being polled a second time, so `one-at-a-time` mode delivers exactly
    // one queued message per turn (upstream guards the second poll with
    // `pendingMessages.length === 0`; follow-up deliveries are carried the
    // same way).
    let mut steering_carried = false;
    // Last completed turn offered to `prepare_next_turn` at the top of every
    // following iteration (upstream `lastCompletedTurn`). Kept across an
    // explicit continuation, exactly like upstream: the same turn is offered
    // again until a new assistant turn replaces it. It deliberately holds
    // ONLY the immutable per-turn payload; the live transcript and
    // produced-message handles are attached at the hook call (see
    // [`record_completed_turn`]), so the loop keeps no second reference into
    // its own `Arc<Context>`/`Arc<Vec<Message>>` between turns — such a
    // reference made the next turn's first `Arc::make_mut` deep-copy the
    // whole transcript, every tool output included, once per turn.
    // `None` (and never populated) when no `prepare_next_turn` hook is
    // installed, since nothing would read it.
    let mut last_completed_turn: Option<CompletedTurn> = None;
    // Total usage across every assistant message of the run (upstream folds
    // per-assistant-message usage into the run totals; the terminal message
    // alone under-counts multi-turn runs).
    let mut usage_total = 0u64;
    // Degenerate-loop guard state (see [`REPEAT_STREAK_STOP`]): the last
    // single-call execution digest, how many turns in a row it repeated
    // unchanged, the digest a nudge already covered (a second full streak of
    // the SAME call stops instead of nudging again), and how many nudges this
    // run has spent ([`REPEAT_NUDGE_LIMIT`]).
    let mut repeat_digest: Option<u64> = None;
    let mut repeat_streak: usize = 0;
    let mut repeat_warned_digest: Option<u64> = None;
    let mut repeat_nudges: usize = 0;
    // Efficient profile: one convergence nudge when the soft turn budget is
    // reached. The run continues; only the prompt gets an extra instruction.
    let mut soft_budget_nudged = false;
    // Efficient profile: set when the cumulative provider-token budget is
    // exhausted. The cap branch below turns it into an identifiable terminal.
    let mut token_budget_hit = false;
    // declareToolChanges state (upstream agent-loop.ts:333-375): the set of
    // tool names declared to the model so far. Seeded from the transcript's
    // system declaration messages so a resumed/replayed session does not
    // re-declare the tools it already declared.
    let mut last_declared: std::collections::BTreeSet<String> = options
        .initial_declared_tools
        .take()
        .unwrap_or_else(|| declared_tool_names(&context.messages).unwrap_or_default());
    // The active-set cell value the run's request declarations currently
    // reflect (see [`refresh_context_tools_from_active_cell`]).
    let mut last_active_cell: Option<Vec<String>> = deps
        .session_env
        .as_ref()
        .and_then(|env| env.active_override.as_ref())
        .and_then(|cell| {
            cell.read()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .clone()
        });

    'agent: loop {
        if preamble_failed || signal.as_ref().is_some_and(AbortSignal::is_aborted) {
            break;
        }
        // Turn cap (pir-native; upstream's loop has no cap). A capped run is
        // INCOMPLETE, so it must not look finished: synthesize an
        // identifiable `StopReason::Error` terminal (the repeat guard's
        // shape) and emit it as a real transcript message, so every host —
        // print's exit mapping included — can report a truncated run instead
        // of an empty success. The cap value itself is unchanged.
        if turns >= deps.max_turns || token_budget_hit {
            let mut stop = if token_budget_hit {
                token_budget_error(deps.max_total_tokens, &terminal)
            } else {
                turn_cap_error(deps.max_turns, &terminal)
            };
            tracing::warn!(
                target: "pir::agent",
                turns,
                max_turns = deps.max_turns,
                max_total_tokens = deps.max_total_tokens,
                token_budget_hit,
                "agent loop: stopping at a run budget (incomplete run)"
            );
            emit_lazy_if_message_lifecycle(&options.events, options.event_interest, || {
                AgentEvent::StreamStart {
                    turn: turns,
                    message: stop.clone(),
                }
            });
            emit_lazy_if_message_lifecycle(&options.events, options.event_interest, || {
                AgentEvent::StreamEnd {
                    turn: turns,
                    message: stop.clone(),
                }
            });
            // The synthetic message is a real transcript message, so it goes
            // through the SAME `message_end` chain a provider message gets:
            // native plugins observe it exactly once and a JS handler's
            // same-role replacement is applied to the terminal, the transcript,
            // the persisted bytes, and the `turn_end` payload (upstream's
            // single ordered handler chain). Event order is unchanged: the
            // `message_end` dispatch still runs between `stream_end` and
            // `turn_end`, exactly as on the provider path.
            if let Some(Message::Assistant(replaced)) = emit_message_end(&deps, "assistant", || {
                serde_json::json!({
                    "type": "message_end",
                    "message": value_payload(&stop),
                })
            })
            .await
            {
                stop = replaced;
            }
            Arc::make_mut(&mut context)
                .messages
                .push(Message::Assistant(stop.clone()));
            Arc::make_mut(&mut new_messages).push(Message::Assistant(stop.clone()));
            persist_message(&options, || Message::Assistant(stop.clone())).await;
            emit_lazy(&options.events, || AgentEvent::TurnEnd {
                turn: turns,
                message: Arc::new(stop.clone()),
                tool_results: Arc::from([]),
            });
            terminal = stop;
            break;
        }
        if deps.soft_turn_budget > 0
            && !soft_budget_nudged
            && turns >= deps.soft_turn_budget
            && !signal.as_ref().is_some_and(AbortSignal::is_aborted)
        {
            soft_budget_nudged = true;
            tracing::warn!(
                target: "pir::agent",
                turn = turns,
                soft_turn_budget = deps.soft_turn_budget,
                "agent loop: injecting convergence nudge at the soft turn budget"
            );
            let nudge = Message::User(UserMessage {
                role: UserRole::User,
                content: vec![ContentBlock::Text(TextContent {
                    text: "You are approaching the turn budget. Stop repeated exploration or verification now: make the smallest remaining change, run the relevant check once, and finish with a concise summary. Do not rerun a command whose output has not changed.".to_owned(),
                    text_signature: None,
                })],
                tools_added: None,
                tools_removed: None,
                sections: None,
                timestamp: pir_ai_types::util::now_ms(),
            });
            // Transient by design: this is a runtime hint for the remaining
            // requests of THIS run, not a user message. Never append it to
            // `new_messages`, never persist it, and never emit a message
            // lifecycle event: otherwise it would appear in the transcript/UI
            // and alter a resumed session's history.
            Arc::make_mut(&mut context).messages.push(nudge);
        }
        // Upstream extension events index turns from 0 (`_turnIndex` starts at
        // 0 and increments after `turn_end`); the loop's `turns` is the 1-based
        // count the host events and the turn cap use. `turn_index` is the ONE
        // zero-based ordinal this iteration's `turn_start` and `turn_end` both
        // report, so the two events can never disagree.
        let turn_index = turns;
        turns += 1;
        turn_counter.store(turns, Ordering::SeqCst);
        // INVARIANT (turn slice): this turn's tool results are exactly the tail
        // `tool_results[turn_results_start..]` — both lists are appended in the
        // same order by the same code and `tool_results` is append-only for the
        // whole run. The former `turn_tool_results: Vec<ToolResultMessage>` was
        // a THIRD owner of every tool result (a deep clone of each result's
        // content per call, tool outputs included) built only to be re-cloned
        // for the `finish_turn` hook; the slice feeds that hook the identical
        // list.
        let turn_results_start = tool_results.len();
        // Per-turn span (upstream `startSpan("agent.turn")`), nesting under the
        // active `agent.run` span. The `Span` handle (not an `enter()` guard —
        // `EnteredSpan` is `!Send` and must not be held across await points) is
        // held for the whole loop iteration; the turn's heavyweight awaits
        // below — compaction, the provider stream, and the tool batch — wrap
        // their futures with `.instrument(turn_span.clone())` so child spans
        // and events record the turn.
        let turn_span = tracing::info_span!("agent.turn", turn = turns);
        // Compaction hook (upstream `prepareNextTurn`) runs BEFORE the
        // steering poll: preparation can be long-running, and messages queued
        // during compaction must be picked up before the next request, not
        // one turn late (#9548 timing).
        if let Some(compact) = options.compaction.as_ref() {
            // SHARED handoff (see [`CompactionFn`]): the hook is handed the
            // run's own handle — the former shape deep-cloned the whole
            // context into `before` on EVERY turn just to detect a compaction
            // and cloned again at the provider boundary. A hook that does not
            // compact returns the SAME `Arc` (identity preserved), so the
            // "did it compact?" check is one pointer comparison.
            let before = Arc::clone(&context);
            let after = compact(Arc::clone(&context))
                .instrument(turn_span.clone())
                .await;
            let compacted = !Arc::ptr_eq(&before, &after);
            context = after;
            // `compaction` fires only when the hook actually compacted
            // (threshold unmet, cancelled, and failed compactions all return
            // the original context unchanged).
            if compacted {
                emit(&options.events, AgentEvent::Compaction { turn: turns });
            }
        }
        // prepare_next_turn (upstream `prepareNextTurn`, run by the session
        // AFTER its compaction step): replacement context/model/thinking
        // state and messages to append before this turn's request. Only runs
        // when a previous turn completed; on the first iteration there is no
        // completed turn to hand over.
        if let (Some(prepare), Some(completed)) = (
            options.prepare_next_turn.as_ref(),
            last_completed_turn.as_ref(),
        ) {
            // Upstream runs compaction on the turn's context BEFORE the
            // generic hook and hands it the LIVE context plus the LIVE
            // produced-message list. Attach the loop's current handles here,
            // at the call: the snapshot is dropped when the hook returns
            // (unless the hook itself retains it), so the loop never holds a
            // second reference that would force the next turn's appends to
            // deep-copy the transcript. A retained snapshot still sees the
            // turn-boundary state it was handed: the loop's later appends
            // clone-on-write.
            let snapshot = prepare_next_turn_snapshot(completed, &context, &new_messages);
            if let Some(update) = prepare(snapshot).instrument(turn_span.clone()).await {
                if let Some(replaced) = update.context {
                    context = replaced;
                }
                if let Some(model) = update.model {
                    current_model = Some(model);
                }
                if let Some(level) = update.thinking_level {
                    current_thinking = level;
                }
                inject_messages(
                    &deps,
                    turns,
                    &mut context,
                    update.messages,
                    &mut new_messages,
                    &options,
                )
                .await;
            }
        }
        // One poll per request: a delivery made after the previous turn is
        // carried in `steering_carried` and is not polled again (upstream
        // guards the second poll with `pendingMessages.length === 0`).
        if !steering_carried {
            inject_prompts(
                &deps,
                turns,
                &mut context,
                options.steering.as_ref(),
                &mut new_messages,
                &options,
            )
            .await;
        }
        steering_carried = false;
        if std::mem::take(&mut first_turn_start_emitted) {
            // The first turn's boundary was emitted with the starting
            // messages (upstream `agent_start` → `turn_start` →
            // `message_start`/`message_end`). Later turns emit it here, after
            // `prepare_next_turn` and the steering poll.
        } else {
            emit_lazy(&options.events, || AgentEvent::TurnStart {
                turn: turns,
                context: Arc::clone(&context),
            });
            emit_extension(
                &deps,
                "turn_start",
                serde_json::json!({
                    "type": "turn_start",
                    "turnIndex": turn_index,
                    "timestamp": pir_ai_types::util::now_ms(),
                }),
            )
            .await;
        }

        // `context` handlers see and may replace the message list right
        // before the model request; `context_with_system` handlers then see
        // the full transcript including the system prompt. Both helpers
        // trigger copy-on-write only when they actually install a
        // replacement, so a handler-free (or handler-no-op) turn keeps the
        // transcript allocation in place.
        apply_extension_context(&deps, &mut context).await;
        apply_extension_context_with_system(&deps, &mut context).await;

        // Re-resolve the request's tool declarations from the session's live
        // active set: a `tool_search` load (or MCP discovery activation) that
        // landed during the previous tool batch must join THIS request's tool
        // list — which is also the top-level executable gate — before
        // declareToolChanges diffs it.
        refresh_context_tools_from_active_cell(&mut context, &deps, &mut last_active_cell);

        // declareToolChanges (upstream agent-loop.ts:333-375): when the
        // executable/declared tool set for this request differs from the last
        // declared set, a system message carrying `toolsAdded`/`toolsRemoved`
        // is injected before the request so the model sees the loadout
        // delta. The declaration participates in the message lifecycle and is
        // persisted with the transcript (replay-safe: resumed sessions seed
        // `last_declared` from the transcript's declaration messages).
        // The diff itself is read-only; the push below is the only write.
        if let Some(mut declaration) = declare_tool_changes(&context, &mut last_declared) {
            // Host lifecycle pair for the declaration message: announced before
            // the extension dispatch and finalized (with any `message_end`
            // replacement applied) before it enters the transcript.
            emit_lazy_if_message_lifecycle(&options.events, options.event_interest, || {
                AgentEvent::MessageStart {
                    turn: turns,
                    message: declaration.clone(),
                }
            });
            emit_extension_lazy(&deps, "message_start", || {
                serde_json::json!({
                    "type": "message_start",
                    "message": message_payload(&declaration),
                })
            })
            .await;
            // The declaration participates in the `message_end` return
            // contract like every other message (upstream: the replaced
            // message is what enters the context and is persisted), so a
            // handler replacement is applied before the push/persist below.
            let declaration_replacement = emit_message_end(&deps, declaration.role(), || {
                serde_json::json!({
                    "type": "message_end",
                    "message": message_payload(&declaration),
                })
            })
            .await;
            if let Some(replaced) = declaration_replacement {
                declaration = replaced;
            }
            emit_lazy_if_message_lifecycle(&options.events, options.event_interest, || {
                AgentEvent::MessageEnd {
                    turn: turns,
                    message: declaration.clone(),
                }
            });
            Arc::make_mut(&mut context)
                .messages
                .push(declaration.clone());
            Arc::make_mut(&mut new_messages).push(declaration.clone());
            persist_message(&options, || declaration.clone()).await;
        }

        // Agent-level turn retry (upstream `AgentSession._prepareRetry` /
        // `continue`, agent-session.ts:1954-1957,3792-3827): a turn whose
        // stream ends with a retryable provider error is re-issued with
        // exponential backoff instead of ending the run. The failed attempt
        // never enters the context, the run's produced list, or the
        // persistence sink, so the retried request sees exactly the history
        // the original request saw (upstream `_omitRecoveryAttempt`; pir has
        // one transcript rather than a raw history plus a projection, so
        // simply not appending is the equivalent). Transport-level retries
        // (`StreamOptions::max_retries`) run INSIDE one stream call and keep
        // their own budget; this loop counts only re-issued turns.
        let message = 'request: loop {
            // `prepare_request` runs per provider request (upstream
            // `prepareRequest`), including a re-issued attempt.
            if let Some(hook) = deps.prepare_request.as_ref() {
                let update = hook(PrepareRequestContext {
                    context: Arc::clone(&context),
                    model: current_model.clone(),
                    thinking_level: current_thinking,
                })
                .await;
                if let Some(update) = update {
                    if let Some(replaced) = update.context {
                        context = replaced;
                    }
                    if let Some(model) = update.model {
                        current_model = Some(model);
                    }
                    if let Some(level) = update.thinking_level {
                        current_thinking = level;
                    }
                }
            }

            // `transform_context` (upstream `transformContext`) runs on the
            // transcript immediately before every provider request, including
            // the first and each retried attempt. The result is REQUEST-LOCAL:
            // `context` (the run transcript the session persists and replays)
            // is never replaced, exactly like upstream, where the transformed
            // message list is only passed to `convertToLlm`.
            let request_context = if let Some(transform) = options.transform_context.as_ref() {
                transform(Arc::clone(&context), signal.clone()).await
            } else {
                Arc::clone(&context)
            };

            let request = ProviderRequest {
                context: request_context,
                model: current_model.clone(),
                thinking_level: current_thinking,
            };
            // `durationMs` uses a monotonic clock around the whole response
            // (upstream records it on the final message of a response).
            let stream_started_at = std::time::Instant::now();
            // First provider request of the process: elapsed since the run
            // started. This is the phase `before_agent_start` / loadout /
            // bootstrap work shows up in.
            if let Some(run_started_at) = run_started_at {
                crate::config::timings::log_phase_once(
                    "provider.first_request_send",
                    "provider.first_request_send",
                    run_started_at.elapsed(),
                );
            }
            let mut message = if let Some(event_stream) = options.event_stream.as_ref() {
                let stream = event_stream(request).await;
                consume_stream(
                    &deps,
                    stream,
                    turns,
                    &options.events,
                    options.event_interest,
                    run_started_at,
                )
                .instrument(turn_span.clone())
                .await
            } else {
                // No stream lifecycle events: the assistant `message_start` still
                // fires at stream start, with the empty message (upstream emits
                // `message_start` with the first partial, agent-loop.ts:416-421).
                emit_lazy_if_message_lifecycle(&options.events, options.event_interest, || {
                    AgentEvent::StreamStart {
                        turn: turns,
                        message: AssistantMessage::default(),
                    }
                });
                emit_extension(
                    &deps,
                    "message_start",
                    serde_json::json!({
                        "type": "message_start",
                        "message": message_payload(&Message::Assistant(AssistantMessage::default())),
                    }),
                )
                .await;
                (deps.stream)(request).instrument(turn_span.clone()).await
            };
            // Record the requested thinking level and monotonic duration onto
            // the finalized message (upstream `Object.assign(await response.result(),
            // { thinkingLevel })` plus `durationMs`).
            //
            // `durationMs` is idempotent here: the provider's
            // `AssistantMessageEventStream` already stamps the terminal
            // message it saw start (and the registry forwarding wrappers keep
            // that value), so a stream-backed turn keeps the exact value a
            // direct `ProviderRegistry::stream`/`complete` caller sees. Only a
            // callback that returns a bare message (no stream lifecycle, e.g.
            // an embedder-injected `StreamFn`) falls back to the loop's own
            // clock measurement.
            if message.duration_ms.is_none() {
                message.duration_ms = Some(
                    u64::try_from(stream_started_at.elapsed().as_millis()).unwrap_or(u64::MAX),
                );
            }
            message.thinking_level = Some(current_thinking);
            // Structural retry verdict for THIS attempt, decided by the
            // provider/transport finalizer while the failure was still a
            // typed `AiError` (see `ai::error::TurnRetryClass`). Take it now,
            // BEFORE any event, replacement, history, or persistence: the
            // carrier is an internal diagnostic and the message that leaves
            // this point is byte-identical to what the provider emitted.
            let turn_retry_class = pir_ai_types::error::take_turn_retry_class(&mut message);
            last_turn_retry_class = turn_retry_class;
            // Single post-finalization `StreamEnd` (the stream's own tail event
            // carries the pre-finalization message; only this one is emitted).
            emit_lazy_if_message_lifecycle(&options.events, options.event_interest, || {
                AgentEvent::StreamEnd {
                    turn: turns,
                    message: message.clone(),
                }
            });
            // Assistant `message_end` (mergeable: handlers may replace the
            // finalized message, keeping the role). The chained replacement is
            // applied BACK onto `message` — upstream copies it onto the live
            // message object before the session persists it
            // (agent-session.ts:1318-1336) — which makes it, in this order:
            // (1) the value the native repair hook below sees (upstream runs every
            // `message_end` handler over the previous handler's output, and the
            // builtin stands in for the JS `pi-tool-repair` handler that the
            // loader keeps off the load list while the builtin is enabled);
            // (2) the terminal message, the transcript entry, and the persisted
            // bytes; (3) the source of the tool calls the loop extracts, so the
            // scheduler's `validate_arguments` preflight sees the replacement's
            // arguments.
            // (Bind the dispatch result BEFORE the assignment: the payload
            // closure borrows `message`, and an `if let` scrutinee's temporaries
            // outlive its body.)
            let message_end_replacement = emit_message_end(&deps, "assistant", || {
                serde_json::json!({
                    "type": "message_end",
                    "message": value_payload(&message),
                })
            })
            .await;
            if let Some(Message::Assistant(replaced)) = message_end_replacement {
                message = replaced;
            }
            // Native `message_end` repair (the `tool-repair` builtin, scope doc
            // §2): applied between the extension dispatch and the message's
            // terminal / context / persistence, so a committed repair precedes
            // both the transcript bytes and the `validate_arguments` preflight of
            // the extracted tool calls. It runs over whatever the extension
            // dispatch left in `message` (the handler chain's replacement when
            // there was one), matching upstream's single ordered handler chain
            // (`emitMessageEnd`); double-running the same repair pipeline is
            // impossible because the loader drops the JS `pi-tool-repair` entry
            // from the load list while `builtin:tool-repair` is on the effective
            // plan (`plugins::loader::tool_repair_precedence`). The hook owns the
            // repair core; `None` (no hook) leaves the message bit-identical.
            if let (Some(repair), Some(active_tools)) = (
                deps.message_end_repair.as_ref(),
                repair_active_tools.as_ref(),
            ) {
                if let Some(repaired) = repair(MessageEndRepairContext {
                    message: message.clone(),
                    model: current_model.clone(),
                    // Refcount bump, not a map rebuild: the lazy view shares
                    // its one materialization across the run's messages.
                    active_tools: active_tools.clone(),
                })
                .await
                {
                    message = repaired;
                }
            }
            // Every attempt's usage was spent, retried or not (upstream counts
            // the failed response's usage in the run totals).
            usage_total = usage_total.saturating_add(message.usage.total_tokens);
            if deps.max_total_tokens > 0 && usage_total >= deps.max_total_tokens {
                token_budget_hit = true;
            }
            // Retry decision (upstream `_isRetryableError` + `_prepareRetry`):
            // an abort is terminal and never retried; context overflow is left
            // to the session's compact-and-retry; only an explicit
            // `RetryableTurn` transport verdict may be re-issued, and a
            // non-retryable/exhausted verdict keeps the historical hard exit.
            let aborted_now = signal.as_ref().is_some_and(AbortSignal::is_aborted);
            let delay = match deps.retry {
                Some(policy)
                    if !aborted_now
                        && retry_attempt < policy.max_retries
                        && retryable_turn_error(
                            &message,
                            current_model.as_ref(),
                            turn_retry_class,
                        ) =>
                {
                    retry_attempt += 1;
                    Some(pir_ai_types::util::retry_delay_ms(
                        policy.base_delay_ms,
                        u64::from(retry_attempt),
                        Some(policy.max_agent_delay_ms),
                    ))
                }
                _ => None,
            };
            let Some(delay_ms) = delay else {
                // This attempt is terminal for the run: close an OPEN retry
                // lifecycle with exactly one `auto_retry_end` (upstream
                // `_handlePostAgentRun`: success for a recovered attempt, the
                // final error when the budget/verdict refused another retry,
                // and "Retry cancelled" for an aborted run).
                if retry_attempt > 0 {
                    let cancelled =
                        aborted_now || matches!(message.stop_reason, StopReason::Aborted);
                    let (success, final_error) = if cancelled {
                        (false, Some("Retry cancelled".to_owned()))
                    } else if matches!(message.stop_reason, StopReason::Error) {
                        // Upstream keeps `finalError` optional; an error with
                        // no message omits the field.
                        (false, message.error_message.clone())
                    } else {
                        (true, None)
                    };
                    if let Some(sink) = deps.retry_events.as_ref() {
                        sink(AgentRetryEvent::End {
                            success,
                            attempt: retry_attempt,
                            final_error,
                        });
                    }
                    // A recovered response closes this retry lifecycle AND
                    // restores the per-response budget for the rest of the
                    // run (upstream resets `_retryAttempt` on success). The
                    // counter used to stay at its last value, so every later
                    // successful turn re-reported `auto_retry_end` and no
                    // later turn could ever retry.
                    if success {
                        retry_attempt = 0;
                    }
                }
                break 'request message;
            };
            if let Some(sink) = deps.retry_events.as_ref() {
                sink(AgentRetryEvent::Start {
                    attempt: retry_attempt,
                    max_attempts: deps
                        .retry
                        .as_ref()
                        .map(|policy| policy.max_retries)
                        .unwrap_or(retry_attempt),
                    delay_ms,
                    error_message: message
                        .error_message
                        .clone()
                        .unwrap_or_else(|| "Unknown error".to_owned()),
                });
            }
            tracing::warn!(
                target: "pir::agent",
                turn = turns,
                attempt = retry_attempt,
                delay_ms,
                error = message.error_message.as_deref().unwrap_or("unknown error"),
                "agent loop: retrying the turn after a retryable provider error"
            );
            // Abortable backoff: a cancel during the wait ends the run like a
            // provider abort (upstream normalizes the in-flight response). TWO
            // sources can end it: the run's own abort signal, and the host's
            // retry handle (`abort_retry`, upstream `abortRetry()` — PIR-BIN-100).
            let wait_abort = deps.retry_wait_abort.as_ref().map(|abort| abort.arm());
            let run_cancelled = async {
                match signal.as_ref() {
                    Some(signal) => signal.cancelled().await,
                    None => std::future::pending().await,
                }
            };
            let retry_cancelled = async {
                match wait_abort.as_ref() {
                    Some(signal) => signal.cancelled().await,
                    None => std::future::pending().await,
                }
            };
            let mut aborted_by_run = false;
            let mut aborted_by_retry = false;
            tokio::select! {
                _ = tokio::time::sleep(std::time::Duration::from_millis(delay_ms)) => {}
                _ = run_cancelled => aborted_by_run = true,
                _ = retry_cancelled => aborted_by_retry = true,
            }
            if aborted_by_run || aborted_by_retry {
                // Upstream `_prepareRetry` catch → `_finishCancelledRetry`:
                // the UI is told the retry is over before the run ends.
                if let Some(sink) = deps.retry_events.as_ref() {
                    sink(AgentRetryEvent::End {
                        success: false,
                        attempt: retry_attempt,
                        final_error: Some("Retry cancelled".to_owned()),
                    });
                }
                message.stop_reason = StopReason::Aborted;
                // `abortRetry()` cancels only the WAIT: upstream never rewrites
                // `message.errorMessage`, so the user keeps the provider error
                // that caused the retry (PIR-BIN-100). A run-level abort still
                // normalizes the message.
                if aborted_by_run {
                    message.error_message = None;
                }
                break 'request message;
            }
            // Re-issue the SAME turn: the failed attempt is not in `context`,
            // `new_messages`, or storage, so the retried request's history is
            // the history the failed request was given.
            continue 'request;
        };
        terminal = message.clone();
        // The turn's tool calls are final here (after the extension
        // `message_end` and the native repair hook); extracting them BEFORE
        // the assistant write lets the batch barrier below open first, so the
        // assistant message that carries a tool batch and its results are
        // never separated by a background completion's custom entry.
        let calls = tool_calls_from_message(&message);
        // B1 (batch boundary): hold the commit tracker's batch barrier from
        // this assistant-message write through the batch's last tool-result
        // write, so a detached (background) completion can never persist its
        // `backgroundToolResult` custom entry between a tool call and its
        // result. The guard is dropped at the end of this loop iteration
        // (before the next batch starts), which is exactly the boundary.
        let _batch_barrier = match deps.commit_tracker.as_ref() {
            Some(tracker) if !calls.is_empty() => Some(tracker.begin_batch().await),
            _ => None,
        };
        Arc::make_mut(&mut context)
            .messages
            .push(Message::Assistant(message.clone()));
        Arc::make_mut(&mut new_messages).push(Message::Assistant(message.clone()));
        persist_message(&options, || Message::Assistant(message.clone())).await;
        // (`usage_total` already counted this turn's attempts above, including
        // any retried one.)

        if matches!(message.stop_reason, StopReason::Error | StopReason::Aborted) {
            // Error/aborted turns run `finish_turn` too (upstream), but the
            // decision is ignored: they remain hard exits.
            let turn_message = Arc::new(message.clone());
            let turn_results: Arc<[ToolResultMessage]> = Arc::from([]);
            let _ = call_finish_turn(
                deps.finish_turn.as_ref(),
                turn_index,
                &turn_message,
                &turn_results,
                &context,
                &new_messages,
            )
            .await;
            emit_lazy(&options.events, || AgentEvent::TurnEnd {
                turn: turns,
                message: Arc::clone(&turn_message),
                tool_results: turn_tool_results_event_shared(options.event_interest, &turn_results),
            });
            // No loop-level `turn_end` extension dispatch: the settle boundary
            // (settle.rs `turn_end_boundary_hook`) is the single dispatch site.
            break;
        }

        // A turn without tool calls breaks the "consecutive identical
        // executions" relation: the guard must not count calls across an
        // intervening text-only/steering/follow-up turn (a false "N in a row"
        // would end a legitimate run).
        if calls.is_empty() {
            repeat_digest = None;
            repeat_streak = 0;
            repeat_warned_digest = None;
        }
        if message.stop_reason == StopReason::Length {
            // A "length" stop means the output was cut off by the token
            // limit, so every tool call in the message may carry truncated
            // arguments. Fail them all instead of executing potentially
            // borked calls (upstream `failToolCallsFromTruncatedMessage`,
            // agent-loop.ts:478-503), with the same per-call lifecycle
            // events a real execution emits.
            for call in &calls {
                emit_lazy(&options.events, || AgentEvent::ToolExecutionStart {
                    turn: turns,
                    event: crate::agent::tool_batch::ToolExecutionEvent::Start {
                        index: call.index,
                        call_id: call.call_id.clone(),
                        tool_name: call.tool_name.clone(),
                        parent_call_id: None,
                    },
                    args: call.arguments.clone(),
                });
                emit_extension_lazy(&deps, "tool_execution_start", || {
                    serde_json::json!({
                        "type": "tool_execution_start",
                        "toolCallId": call.call_id,
                        "toolName": call.tool_name,
                        "args": call.arguments,
                    })
                })
                .await;
                let finalized = error_results_for_length(std::slice::from_ref(call));
                for finalized in finalized {
                    let is_error = finalized.is_error();
                    let duration_ms = finalized.duration_ms;
                    let tool_name = finalized.tool_name.clone();
                    let call_id = finalized.call_id.clone();
                    emit_lazy(&options.events, || AgentEvent::ToolExecutionEnd {
                        turn: turns,
                        event: crate::agent::tool_batch::ToolExecutionEvent::End {
                            index: finalized.index,
                            call_id: call_id.clone(),
                            tool_name: tool_name.clone(),
                            is_error,
                            duration_ms,
                            parent_call_id: None,
                        },
                        result: crate::agent::tool_execution::finalized_tool_result_event_json(
                            &finalized,
                        ),
                    });
                    emit_extension_lazy(&deps, "tool_execution_end", || {
                        serde_json::json!({
                            "type": "tool_execution_end",
                            "toolCallId": call_id,
                            "toolName": tool_name,
                            "result": crate::agent::tool_execution::finalized_tool_result_event_json(
                                &finalized,
                            ),
                            "isError": is_error,
                        })
                    })
                    .await;
                    // The end frame has been built from the finalized call;
                    // the conversion below CONSUMES it (the result's text
                    // moves into the message instead of being copied).
                    let mut result = to_tool_result_message(
                        finalized,
                        &message,
                        None,
                        None,
                        deps.tool_result_max_bytes,
                    );
                    // Tool-result messages participate in the message
                    // lifecycle in UPSTREAM order (agent-loop.ts:946-951
                    // `emitToolResultMessage`: `message_start`, then
                    // `message_end`, and only then does the result enter the
                    // context — the session persists it while the `message_end`
                    // listener is awaited), so a `message_end` replacement is
                    // what the context, the tool-result list, the run's
                    // new-message list and the persistence sink record.
                    emit_lazy_if_message_lifecycle(&options.events, options.event_interest, || {
                        AgentEvent::MessageStart {
                            turn: turns,
                            message: Message::ToolResult(result.clone()),
                        }
                    });
                    emit_extension_lazy(&deps, "message_start", || {
                        serde_json::json!({
                            "type": "message_start",
                            "message": value_payload(&result),
                        })
                    })
                    .await;
                    let result_replacement = emit_message_end(&deps, "toolResult", || {
                        serde_json::json!({
                            "type": "message_end",
                            "message": value_payload(&result),
                        })
                    })
                    .await;
                    if let Some(Message::ToolResult(replaced)) = result_replacement {
                        result = replaced;
                    }
                    emit_lazy_if_message_lifecycle(&options.events, options.event_interest, || {
                        AgentEvent::MessageEnd {
                            turn: turns,
                            message: Message::ToolResult(result.clone()),
                        }
                    });
                    Arc::make_mut(&mut context)
                        .messages
                        .push(Message::ToolResult(result.clone()));
                    tool_results.push(result.clone());
                    Arc::make_mut(&mut new_messages).push(Message::ToolResult(result.clone()));
                    persist_message(&options, || Message::ToolResult(result.clone())).await;
                }
            }
            let turn_message = Arc::new(message.clone());
            let turn_results: Arc<[ToolResultMessage]> =
                Arc::from(&tool_results[turn_results_start..]);
            let decision = call_finish_turn(
                deps.finish_turn.as_ref(),
                turn_index,
                &turn_message,
                &turn_results,
                &context,
                &new_messages,
            )
            .await;
            emit_lazy(&options.events, || AgentEvent::TurnEnd {
                turn: turns,
                message: Arc::clone(&turn_message),
                tool_results: turn_tool_results_event_shared(options.event_interest, &turn_results),
            });
            // No loop-level `turn_end` extension dispatch: the settle boundary
            // (settle.rs `turn_end_boundary_hook`) is the single dispatch site.
            record_completed_turn(
                options.prepare_next_turn.as_ref(),
                options.prepare_next_turn_needs_completed,
                &mut last_completed_turn,
                turn_index,
                &turn_message,
                &turn_results,
            );
            if decision == Some(FinishTurnAction::End) {
                break;
            }
            // Upstream only reaches `hasMoreToolCalls = !executedToolBatch
            // .terminate` inside the `toolCalls.length > 0` branch
            // (agent-loop.ts:263-272). A length stop with tool calls therefore
            // continues (the failed results are in the transcript, so the
            // model can re-issue the calls); a length stop with NO tool calls
            // leaves `hasMoreToolCalls` false and ends the turn — re-issuing
            // the request would hit the same output cap forever and the
            // truncated message is the run's final response (print mode's
            // `length` exit-1 path depends on the loop returning).
            if calls.is_empty() {
                if inject_prompts(
                    &deps,
                    turns,
                    &mut context,
                    options.steering.as_ref(),
                    &mut new_messages,
                    &options,
                )
                .await
                {
                    steering_carried = true;
                    continue;
                }
                if inject_prompts(
                    &deps,
                    turns,
                    &mut context,
                    deps.follow_up.as_ref(),
                    &mut new_messages,
                    &options,
                )
                .await
                {
                    steering_carried = true;
                    continue;
                }
                if inject_prompts(
                    &deps,
                    turns,
                    &mut context,
                    deps.background_follow_up.as_ref(),
                    &mut new_messages,
                    &options,
                )
                .await
                {
                    steering_carried = true;
                    continue;
                }
                if decision == Some(FinishTurnAction::Continue) {
                    continue;
                }
                break 'agent;
            }
            // Steering queued during the turn is picked up by the top-of-turn
            // poll.
            continue;
        } else if !calls.is_empty() {
            let tool_context = ToolContext {
                cwd: deps.cwd.clone(),
                signal: signal.clone(),
                nested: Some(Arc::new(NestedToolExecutor::root(Arc::clone(&nested)))),
                session_env: deps.session_env.clone(),
                held_mutation_keys: None,
                // Live partial-result channel (upstream tool `onUpdate`): the
                // shell tools stream throttled snapshots through it. The
                // run-level channel (print and other session-less hosts) wins
                // over the session environment's.
                //
                // The host `tool_execution_update` event is emitted here, at
                // the loop's single update seam (upstream
                // `emitToolExecutionUpdate`, agent-loop.ts:779-788), and the
                // underlying channel still receives the payload unchanged.
                // The scheduler stamps `toolCallId`/`toolName`/`args` onto the
                // partial snapshot; a nested id (`<parent>/<n>`) yields
                // `parentToolCallId`. The wrapper is installed only when a
                // host event stream or an underlying sink observes updates.
                on_update: {
                    let base = deps.tool_updates.clone().or_else(|| {
                        deps.session_env
                            .as_ref()
                            .and_then(|env| env.on_update.clone())
                    });
                    let events = options.events.clone();
                    // No observer at all: keep the historical `None` so tools
                    // skip partial-result construction entirely (bare
                    // embedders).
                    if events.is_none() && base.is_none() {
                        None
                    } else {
                        let turn = turns;
                        Some(Arc::new(move |payload: serde_json::Value| {
                            // Only unpack the payload when a host event handler
                            // will read the structured event. With just the
                            // session/plugin update sink installed (`base`),
                            // `emit_lazy` is a no-op, and the unpack cloned
                            // the partial result and arguments on every
                            // throttled shell snapshot for nobody.
                            if events.is_some() {
                                // With a second consumer (`base`) the original
                                // payload is still needed; without one it can
                                // be consumed so the snapshot moves into the
                                // event instead of being deep-copied.
                                if let Some(base) = base.as_ref() {
                                    let parts =
                                        crate::agent::tool_execution::tool_update_parts(&payload);
                                    emit_lazy(&events, || AgentEvent::ToolExecutionUpdate {
                                        turn,
                                        call_id: parts.call_id,
                                        tool_name: parts.tool_name,
                                        parent_call_id: parts.parent_call_id,
                                        args: parts.args,
                                        partial: parts.partial,
                                    });
                                    base(payload);
                                } else {
                                    let parts =
                                        crate::agent::tool_execution::tool_update_parts_owned(
                                            payload,
                                        );
                                    emit_lazy(&events, || AgentEvent::ToolExecutionUpdate {
                                        turn,
                                        call_id: parts.call_id,
                                        tool_name: parts.tool_name,
                                        parent_call_id: parts.parent_call_id,
                                        args: parts.args,
                                        partial: parts.partial,
                                    });
                                }
                            } else if let Some(base) = base.as_ref() {
                                base(payload);
                            }
                        }))
                    }
                },
                background: false,
                // The session's own agent dir reaches every tool call here, so
                // the shell tools read THIS session's settings instead of
                // re-resolving `PIR_AGENT_DIR` per command.
                agent_dir: deps
                    .session_env
                    .as_ref()
                    .and_then(|env| env.agent_dir.clone())
                    .map(Arc::new),
            };
            // Extension `tool_call` is dispatched by the scheduler itself,
            // after `prepareArguments`/schema validation and before execution
            // (`tool_scheduler/prepare.rs`), so a handler never sees an
            // invalid-argument call and a rewritten input is not re-validated.
            //
            // MCP reach readiness (upstream the `mcp` extension's `tool_call`
            // handler): a call that reaches MCP tools waits for the servers it
            // may reach, so their tools are registered before it runs. The
            // wait runs on the model's calls, before the scheduler's gate; an
            // extension rewriting the input cannot change which servers the
            // tool itself declares a reach for.
            if let Some(wait_for_reach) = deps.tool_call_wait.clone() {
                wait_for_reach(Arc::clone(&deps.tools), calls.clone()).await;
            }
            // Stream the batch's lifecycle events as they are produced: the
            // scheduler reports every preflight start (before any call runs)
            // and every end at that call's completion. A bounded channel feeds
            // a consumer driven concurrently with the batch below, so the TUI
            // renders each tool result as soon as its call finishes instead of
            // waiting for the slowest sibling. The capacity covers every start
            // and end this batch can produce (2 per call), so a `try_send`
            // can never drop an event even if the consumer is busy.
            let progress_capacity = calls.len().saturating_mul(2).saturating_add(16).max(64);
            let (progress_tx, mut progress_rx) =
                tokio::sync::mpsc::channel::<ToolProgressItem>(progress_capacity);
            // The observer handles are captured so the sink can decide, per
            // event, whether an End frame's full result will be read at all.
            // `emit_tool_progress` returns before touching the frame when no
            // face observes `tool_execution_end`; building (and cloning) the
            // result JSON for that frame was pure per-call cost, and a tool
            // result can be large (spilled output, image blocks).
            let progress_events = options.events.clone();
            let progress_extensions = deps.extensions.clone();
            let progress_plugins = deps.plugin_events.clone();
            let progress_sink: crate::agent::tool_scheduler::ToolExecutionProgress = {
                let progress_tx = progress_tx.clone();
                Arc::new(move |event, finalized| {
                    let wants_result = progress_events.is_some()
                        || progress_extensions
                            .as_ref()
                            .is_some_and(|runtime| runtime.has_handlers("tool_execution_end"))
                        || progress_plugins
                            .as_ref()
                            .is_some_and(|host| host.has_native_handlers("tool_execution_end"));
                    let result = if wants_result {
                        finalized
                            .map(crate::agent::tool_execution::finalized_tool_result_event_json)
                    } else {
                        None
                    };
                    if progress_tx
                        .try_send(ToolProgressItem { event, result })
                        .is_err()
                    {
                        // Unreachable by construction (see the capacity above);
                        // never panic on a tool execution path.
                        tracing::error!(
                            target: "pir::agent",
                            "tool progress channel overflow: lifecycle event dropped"
                        );
                    }
                })
            };
            // The sink (inside the batch future) holds the only sender, so the
            // channel ends exactly when the batch does.
            drop(progress_tx);
            // W16-D11: a model-issued call resolves against the EXECUTABLE set
            // — upstream `agent.state.tools = declared` (agent-session.ts:1623)
            // is what the loop looks a call up in (agent-loop.ts:713-723). The
            // registry is the full registered set (the F12 rule keeps
            // `codemode`/`tool_search`/nested calls able to reach every tool), so
            // the batch needs its own boundary: this request's declared
            // definitions (`context.tools`) plus the run's active `direct` tools.
            // The second half is exactly the `direct` names inside
            // `LoopDeps::nested_callable`; a `codemode`/`deferred` tool is NOT
            // top-level executable unless it is declared (an explicit
            // activation puts it in `context.tools`) — the full callable set
            // stays with `ctx.executeTool`/nested calls (`NestedShared`), which
            // this batch gate must not widen. Hook-hidden declarations stay
            // active `direct` tools, so they remain executable (upstream
            // `agent.state.tools`). A registered tool in neither set fails
            // exactly like an absent one. `nested_callable: None` keeps the
            // historical registry-wide behavior for hosts that declare no
            // callable set.
            let batch_callable = deps.nested_callable.as_ref().map(|callable| {
                let mut names: std::collections::BTreeSet<String> =
                    std::collections::BTreeSet::new();
                if let Some(declared) = context.tools.as_ref() {
                    names.extend(declared.iter().map(|tool| tool.name.clone()));
                }
                names.extend(
                    callable
                        .iter()
                        .filter(|name| {
                            deps.tools
                                .get(name)
                                .is_some_and(|tool| tool.exposure() == ToolExposure::Direct)
                        })
                        .cloned(),
                );
                Arc::new(names)
            });
            let mut batch_scheduler = deps.scheduler.clone().with_progress(progress_sink);
            if let Some(callable) = batch_callable {
                batch_scheduler = batch_scheduler.with_callable(callable);
            }
            let batch_tools = Arc::clone(&deps.tools);
            let batch_hooks = hooks.clone();
            let batch_span = turn_span.clone();
            let run = async move {
                batch_scheduler
                    .execute_batch_with_owned_hooks(calls, &batch_tools, &tool_context, batch_hooks)
                    .instrument(batch_span)
                    .await
            };
            tokio::pin!(run);
            // `tool_execution_start.args` resolves from the assistant
            // message's own call payload (upstream's start frame carries the
            // model's arguments; a `tool_call` handler rewrite happens later,
            // inside the scheduler's preflight).
            let outcome: ToolBatchOutcome = loop {
                tokio::select! {
                    // Progress first: the scheduler yields after preflight, so
                    // this drains every start (and any end already produced)
                    // before the batch future is polled again — observers see
                    // starts before the calls execute, and ends as they land.
                    biased;
                    item = progress_rx.recv() => {
                        match item {
                            Some(item) => {
                                emit_tool_progress(&options.events, &deps, turns, &message, item)
                                    .await;
                            }
                            None => {
                                // The batch future owns the only sender, so a
                                // closed channel means the batch is finished
                                // (or dropped) — never a reason to panic on a
                                // production tool path. Drive the pinned
                                // future to its output; when the sender closed
                                // early this is the exact outcome the batch
                                // produced, otherwise it waits for it like the
                                // other select arm would.
                                let outcome = (&mut run).await;
                                break outcome;
                            }
                        }
                    }
                    outcome = &mut run => break outcome,
                }
            };
            // Drain whatever was produced after the last consumer poll so no
            // event (and no end) is lost before the batch result is used.
            progress_rx.close();
            while let Some(item) = progress_rx.recv().await {
                emit_tool_progress(&options.events, &deps, turns, &message, item).await;
            }
            // Per-call `tool_result` dispatch already happened inside the
            // scheduler (after each tool and its `after` hook, before that
            // call's `tool_execution_end`), and its merge is applied to
            // `outcome.results` there. Gate-blocked calls re-join the batch as
            // synthesized error results through the same path, so the
            // transcript stays 1:1 with the model's calls.
            // Bounded `nestedCalls` records: each executed call's nested
            // calls (including descendants) attach to its tool result,
            // together with their combined usage.
            let mut nested_records: std::collections::HashMap<
                String,
                crate::agent::nested_tool_calls::NestedCallSummary,
            > = outcome
                .results
                .iter()
                .filter_map(|finalized| {
                    nested
                        .take_record(&finalized.call_id)
                        .map(|record| (finalized.call_id.clone(), record))
                })
                .collect();
            // The terminating verdict is read here, before the results are
            // CONSUMED below (the conversion moves each result's text into its
            // message): `should_terminate` is a pure read of the same results,
            // so computing it first is value-identical.
            let batch_terminates = outcome.should_terminate();
            // The results are consumed BY VALUE: the tool result's text,
            // details, images and structured content move into the
            // tool-result message instead of being deep-copied alongside the
            // still-live finalized call.
            for finalized in outcome.results {
                // Consume the recorded nested summary: both fields move out
                // instead of the summary being cloned and `calls` cloned again.
                let (nested_calls, nested_usage) = match nested_records.remove(&finalized.call_id) {
                    Some(summary) => (summary.calls, summary.usage),
                    None => (None, None),
                };
                // Usage on the tool-result message: the `tool_result`
                // handler-reported usage combined with the nested calls'
                // recorded usage (upstream agent-session.ts:1110-1112; nested
                // results are not persisted, so their usage is only counted
                // through the recorder). The scheduler's per-call finalize
                // already replaced the `after` hook's usage with a
                // `tool_result` handler report when one was returned, so
                // `finalized.usage` is the correct base value here.
                let base_usage = finalized.usage;
                let usage = match nested_usage {
                    Some(nested) => Some(match base_usage {
                        Some(base) => crate::agent::nested_tool_calls::combine_usage(base, nested),
                        None => nested,
                    }),
                    None => base_usage,
                };
                // The commit tracker keys on the id the call was REQUESTED
                // with: the `message_end` replacement applied below may carry a
                // different id, so capture this one before the conversion
                // consumes the finalized call.
                let commit_call_id = finalized.call_id.clone();
                let mut result = to_tool_result_message(
                    finalized,
                    &message,
                    nested_calls,
                    usage,
                    deps.tool_result_max_bytes,
                );
                // Tool-result messages participate in the message lifecycle in
                // UPSTREAM order (agent-loop.ts:946-951 `emitToolResultMessage`:
                // `message_start`, then `message_end`, and only then does the
                // result enter the context — the session persists it while the
                // `message_end` listener is awaited), so a `message_end`
                // replacement is what the context, the tool-result list, the
                // run's new-message list and the persistence sink record.
                emit_lazy_if_message_lifecycle(&options.events, options.event_interest, || {
                    AgentEvent::MessageStart {
                        turn: turns,
                        message: Message::ToolResult(result.clone()),
                    }
                });
                emit_extension_lazy(&deps, "message_start", || {
                    serde_json::json!({
                        "type": "message_start",
                        "message": value_payload(&result),
                    })
                })
                .await;
                let result_replacement = emit_message_end(&deps, "toolResult", || {
                    serde_json::json!({
                        "type": "message_end",
                        "message": value_payload(&result),
                    })
                })
                .await;
                if let Some(Message::ToolResult(replaced)) = result_replacement {
                    result = replaced;
                }
                emit_lazy_if_message_lifecycle(&options.events, options.event_interest, || {
                    AgentEvent::MessageEnd {
                        turn: turns,
                        message: Message::ToolResult(result.clone()),
                    }
                });
                // Move the result into the run aggregate, then reborrow: the
                // three remaining owners (context transcript, produced list,
                // persistence closure) each need a copy anyway, and the old
                // shape cloned the whole body a fourth time just to keep
                // `result` alive.
                tool_results.push(result);
                if let Some(result) = tool_results.last() {
                    Arc::make_mut(&mut context)
                        .messages
                        .push(Message::ToolResult(result.clone()));
                    Arc::make_mut(&mut new_messages).push(Message::ToolResult(result.clone()));
                    persist_message(&options, || Message::ToolResult(result.clone())).await;
                }
                // A1: the tool result is now in storage. Release any
                // background completion waiting to append a
                // `backgroundToolResult` custom entry after it. Called for
                // EVERY result, not only detached ones: a nested
                // `ctx.executeTool(..., { background: true })` completion
                // waits on its enclosing model-issued call's id, which is
                // this result. No-op when no gate is registered. The batch
                // barrier above still holds the persist itself until the
                // whole batch is written (B1).
                if let Some(tracker) = deps.commit_tracker.as_ref() {
                    tracker.commit_key(&commit_call_id);
                }
            }
            // Degenerate-loop guard (pir-native; upstream has none). A single
            // tool call repeated with the SAME arguments and the SAME
            // model-visible result is making no progress. A measured leg
            // repeated one bash call 489 times (511 turns, 17.4M tokens) until
            // its harness wall; intervening at twenty removes ~96% of that
            // cost while a changed result — the normal polling case — resets
            // the streak.
            //
            // Nudge-then-stop: a first trip may be legitimate polling whose
            // result happens to be stable, so it injects a steering message
            // telling the model to change approach and restarts the streak for
            // the SAME digest; a SECOND trip of a streak the model was already
            // warned about (and ignored) stops the run.
            match batch_digest(&message, &tool_results[turn_results_start..]) {
                Some(digest) if repeat_digest == Some(digest) => repeat_streak += 1,
                Some(digest) => {
                    repeat_digest = Some(digest);
                    repeat_streak = 1;
                    repeat_warned_digest = None;
                }
                None => {
                    repeat_digest = None;
                    repeat_streak = 0;
                    repeat_warned_digest = None;
                }
            }
            if repeat_streak >= REPEAT_STREAK_STOP
                && !signal.as_ref().is_some_and(AbortSignal::is_aborted)
            {
                let warned = repeat_digest.is_some() && repeat_warned_digest == repeat_digest;
                if !warned && repeat_nudges < REPEAT_NUDGE_LIMIT {
                    repeat_warned_digest = repeat_digest;
                    repeat_nudges += 1;
                    let nudge_text = repeat_nudge_text(repeat_streak);
                    tracing::warn!(
                        target: "pir::agent",
                        streak = repeat_streak,
                        "agent loop: nudging a degenerate run (identical tool calls with unchanged results)"
                    );
                    // Delivered exactly like a steering message: it is a real
                    // transcript/user message, persisted at its append, and the
                    // next request carries it.
                    let nudge = Message::User(UserMessage {
                        role: UserRole::User,
                        content: vec![ContentBlock::Text(TextContent {
                            text: nudge_text,
                            text_signature: None,
                        })],
                        tools_added: None,
                        tools_removed: None,
                        sections: None,
                        timestamp: pir_ai_types::util::now_ms(),
                    });
                    Arc::make_mut(&mut context).messages.push(nudge.clone());
                    Arc::make_mut(&mut new_messages).push(nudge.clone());
                    persist_message(&options, || nudge.clone()).await;
                    // The warning trip does not count toward the next one: the
                    // model gets a full streak to change course. Fall through
                    // to the normal `finish_turn`/`turn_end` sequence so the
                    // turn still settles like any other.
                    repeat_streak = 0;
                } else {
                    tracing::warn!(
                        target: "pir::agent",
                        streak = repeat_streak,
                        "agent loop: stopping a degenerate run (identical tool calls with unchanged results)"
                    );
                    let error = format!(
                        "Stopped after {repeat_streak} identical tool calls in a row (same name, arguments and result): the run is making no progress. Change the approach or finish the task."
                    );
                    let mut stop = AssistantMessage {
                        api: message.api.clone(),
                        provider: message.provider.clone(),
                        model: message.model.clone(),
                        stop_reason: StopReason::Error,
                        error_message: Some(error),
                        timestamp: pir_ai_types::util::now_ms(),
                        ..AssistantMessage::default()
                    };
                    emit_lazy_if_message_lifecycle(&options.events, options.event_interest, || {
                        AgentEvent::StreamStart {
                            turn: turns,
                            message: stop.clone(),
                        }
                    });
                    emit_lazy_if_message_lifecycle(&options.events, options.event_interest, || {
                        AgentEvent::StreamEnd {
                            turn: turns,
                            message: stop.clone(),
                        }
                    });
                    // The synthetic assistant message is a real transcript
                    // message, so it goes through the SAME `message_end` chain
                    // a provider message gets (native fan-out + the JS
                    // handler chain, whose same-role replacement is applied).
                    // Event order is unchanged: `message_end` still runs
                    // between `stream_end` and `turn_end`.
                    if let Some(Message::Assistant(replaced)) =
                        emit_message_end(&deps, "assistant", || {
                            serde_json::json!({
                                "type": "message_end",
                                "message": value_payload(&stop),
                            })
                        })
                        .await
                    {
                        stop = replaced;
                    }
                    Arc::make_mut(&mut context)
                        .messages
                        .push(Message::Assistant(stop.clone()));
                    Arc::make_mut(&mut new_messages).push(Message::Assistant(stop.clone()));
                    persist_message(&options, || Message::Assistant(stop.clone())).await;
                    // M23: the synthetic terminal turn is still a completed
                    // turn, so it runs the SAME `finish_turn` -> `turn_end`
                    // sequence as every other one (upstream `finishTurn`
                    // precedes the turn's `TurnEnd`). The pre-fix branch
                    // emitted `turn_end` alone, so a host/plugin observing
                    // `finish_turn` (session boundary drafts, completion
                    // records, prompt-loop budget checks) never saw the turn
                    // that actually ENDED the run. The tool results are this
                    // turn's real ones, not an empty slice.
                    let turn_message = Arc::new(stop.clone());
                    let turn_results: Arc<[ToolResultMessage]> =
                        Arc::from(&tool_results[turn_results_start..]);
                    let _ = call_finish_turn(
                        deps.finish_turn.as_ref(),
                        turn_index,
                        &turn_message,
                        &turn_results,
                        &context,
                        &new_messages,
                    )
                    .await;
                    record_completed_turn(
                        options.prepare_next_turn.as_ref(),
                        options.prepare_next_turn_needs_completed,
                        &mut last_completed_turn,
                        turn_index,
                        &turn_message,
                        &turn_results,
                    );
                    emit_lazy(&options.events, || AgentEvent::TurnEnd {
                        turn: turns,
                        message: Arc::clone(&turn_message),
                        tool_results: turn_tool_results_event_shared(
                            options.event_interest,
                            &turn_results,
                        ),
                    });
                    terminal = stop;
                    break;
                }
            }
            // `finish_turn` runs BEFORE `turn_end` (upstream ordering). One
            // shared payload serves the hook, the event and the completion
            // record; the old shape deep-copied the assistant message and the
            // tool-result vec once per consumer.
            let turn_message = Arc::new(message.clone());
            let turn_results: Arc<[ToolResultMessage]> =
                Arc::from(&tool_results[turn_results_start..]);
            let decision = call_finish_turn(
                deps.finish_turn.as_ref(),
                turn_index,
                &turn_message,
                &turn_results,
                &context,
                &new_messages,
            )
            .await;
            emit_lazy(&options.events, || AgentEvent::TurnEnd {
                turn: turns,
                message: Arc::clone(&turn_message),
                tool_results: turn_tool_results_event_shared(options.event_interest, &turn_results),
            });
            // NOTE: `turn_end` extension dispatch is NOT emitted here: the
            // session-level boundary hook (agent_session/settle.rs
            // `turn_end_boundary_hook`, wrapped into `deps.finish_turn`) is the
            // SINGLE dispatch site (upstream runner.ts emitBoundary), carrying
            // entries/continue/context/outcome. The loop-level emission was
            // removed because it fired alongside the boundary and double-
            // dispatched to the same JS handlers. The host `AgentEvent::TurnEnd`
            // event above is unaffected.
            record_completed_turn(
                options.prepare_next_turn.as_ref(),
                options.prepare_next_turn_needs_completed,
                &mut last_completed_turn,
                turn_index,
                &turn_message,
                &turn_results,
            );
            if decision == Some(FinishTurnAction::End) {
                break;
            }
            if signal.as_ref().is_some_and(AbortSignal::is_aborted) {
                break;
            }
            // A terminating batch only ends the TOOL phase (upstream:
            // hasMoreToolCalls=false) ???steering and follow-up still get
            // their poll, so a queued redirect is not dropped by a
            // terminate (agent-loop.ts:241,263,267).
            if batch_terminates {
                if inject_prompts(
                    &deps,
                    turns,
                    &mut context,
                    options.steering.as_ref(),
                    &mut new_messages,
                    &options,
                )
                .await
                {
                    steering_carried = true;
                    continue;
                }
                // `hasMoreToolCalls` is false for a terminating batch, so the
                // ordinary user follow-ups get their poll here too (upstream
                // only drains them once the inner tool loop stops). Without
                // this poll a follow-up queued during the terminating batch
                // waited for the NEXT prompt even though the run had stopped
                // calling tools — the redirect was silently delayed.
                if inject_prompts(
                    &deps,
                    turns,
                    &mut context,
                    deps.follow_up.as_ref(),
                    &mut new_messages,
                    &options,
                )
                .await
                {
                    steering_carried = true;
                    continue;
                }
                if inject_prompts(
                    &deps,
                    turns,
                    &mut context,
                    deps.background_follow_up.as_ref(),
                    &mut new_messages,
                    &options,
                )
                .await
                {
                    // Follow-ups are carried into the next request like
                    // steering (upstream keeps both as `pendingMessages`), so
                    // the next turn must not poll a second message.
                    steering_carried = true;
                    continue;
                }
                if decision == Some(FinishTurnAction::Continue) {
                    // The continuation decision guarantees exactly one more
                    // provider request; with nothing scheduled, continue with
                    // the current context.
                    continue;
                }
                break;
            }
            // Steering is deliberately checked between tool turns, allowing a
            // user message to redirect the next model request.
            if inject_prompts(
                &deps,
                turns,
                &mut context,
                options.steering.as_ref(),
                &mut new_messages,
                &options,
            )
            .await
            {
                steering_carried = true;
            }
            // A6: detached background completions live on their OWN inbox.
            // The terminal polls below never run for a model that keeps
            // calling tools, so poll that inbox at every batch boundary too:
            // the frame then reaches the next request as a user message after
            // this batch's persisted tool results. User follow-ups are NOT
            // polled here (upstream only reads them once the inner tool loop
            // stops).
            if inject_prompts(
                &deps,
                turns,
                &mut context,
                deps.background_follow_up.as_ref(),
                &mut new_messages,
                &options,
            )
            .await
            {
                steering_carried = true;
            }
            continue;
        } else {
            let turn_message = Arc::new(message.clone());
            let turn_results: Arc<[ToolResultMessage]> = Arc::from([]);
            let decision = call_finish_turn(
                deps.finish_turn.as_ref(),
                turn_index,
                &turn_message,
                &turn_results,
                &context,
                &new_messages,
            )
            .await;
            emit_lazy(&options.events, || AgentEvent::TurnEnd {
                turn: turns,
                message: Arc::clone(&turn_message),
                tool_results: turn_tool_results_event_shared(options.event_interest, &turn_results),
            });
            // No loop-level `turn_end` extension dispatch: the settle boundary
            // (settle.rs `turn_end_boundary_hook`) is the single dispatch site.
            record_completed_turn(
                options.prepare_next_turn.as_ref(),
                options.prepare_next_turn_needs_completed,
                &mut last_completed_turn,
                turn_index,
                &turn_message,
                &turn_results,
            );
            if decision == Some(FinishTurnAction::End) {
                break;
            }
            if inject_prompts(
                &deps,
                turns,
                &mut context,
                options.steering.as_ref(),
                &mut new_messages,
                &options,
            )
            .await
            {
                steering_carried = true;
                continue;
            }
            if inject_prompts(
                &deps,
                turns,
                &mut context,
                deps.follow_up.as_ref(),
                &mut new_messages,
                &options,
            )
            .await
            {
                steering_carried = true;
                continue;
            }
            if inject_prompts(
                &deps,
                turns,
                &mut context,
                deps.background_follow_up.as_ref(),
                &mut new_messages,
                &options,
            )
            .await
            {
                steering_carried = true;
                continue;
            }
            if decision == Some(FinishTurnAction::Continue) {
                // No natural request was selected, so fulfill the continuation
                // decision with one context-only turn (upstream agent-loop.ts
                // ~311-314).
                continue;
            }
            break 'agent;
        }
    }

    let aborted = signal.as_ref().is_some_and(AbortSignal::is_aborted);
    // Run summary (upstream `TelemetryContext.setStatus` + terminal `addEvent`
    // on the `agent.run` span): one line per run with the turn count, abort
    // flag, and terminal stop reason. `debug!` by default: upstream routes
    // this to telemetry, not stderr, so surfacing it at INFO made every
    // print-mode run noisier than real pi (`--verbose`/RUST_LOG still show it).
    tracing::debug!(
        turns,
        aborted,
        stop_reason = %terminal.stop_reason,
        "agent run finished"
    );
    // Upstream `_willRetryAfterAgentEnd`: an abort never retries, the budget
    // must have room, and the last attempt must actually be retryable. The
    // loop re-issues retryable turns itself, so a value computed here is
    // `false` for a terminal that was already given its chance; the field can
    // become true only if a future loop variant hands a retryable terminal
    // back to the host mid-budget.
    let will_retry = !aborted
        && deps.retry.as_ref().is_some_and(|policy| {
            retry_attempt < policy.max_retries
                && retryable_turn_error(&terminal, current_model.as_ref(), last_turn_retry_class)
        });
    let result = Arc::new(LoopResult {
        terminal,
        // Refcount bump: the run's shared transcript handle moves into the
        // result (the former shape materialized an owned copy here).
        context,
        tool_results,
        // The shared handle becomes the result's owned list (a move when the
        // last per-turn snapshot is gone; a clone only if a hook retained it).
        new_messages: Arc::unwrap_or_clone(new_messages),
        // The finalized starting messages the loop appended (empty for the
        // announce-only `preamble_messages` form): ephemeral hosts extend
        // their in-memory transcript with these before `new_messages`.
        preamble: finalized_preamble,
        start_messages: starting_messages,
        turns,
        aborted,
        usage_total,
        will_retry,
    });
    emit_lazy(&options.events, || AgentEvent::AgentEnd {
        // Share the ONE allocation with the event (and with a
        // `run_with_options_shared` caller); the old shape deep-cloned the
        // result here.
        result: Arc::clone(&result),
    });
    emit_extension_lazy(&deps, "agent_end", || {
        // Upstream `AgentEndEvent.messages` is `newMessages`, which starts
        // with the run's initial messages (`declareToolChanges(context,
        // prompts)`, agent-loop.ts:119-122) and ends with everything the
        // loop produced (agent-loop.ts:329). `declareToolChanges` puts its
        // tool-declaration system message BEFORE the prompts
        // (agent-loop.ts:342-372), so the merge inserts the starting messages
        // after the produced list's leading system message(s), not before
        // them. pir keeps the starting messages out of
        // `LoopResult::new_messages` (their historical produced-only
        // contract), so the extension payload merges them here:
        // declaration(s), prompt(s), then the assistant/tool results in
        // produced order.
        let leading_system = result
            .new_messages
            .iter()
            .take_while(|message| matches!(message, Message::System(_)))
            .count();
        let messages: Vec<_> = result.new_messages[..leading_system]
            .iter()
            .chain(result.start_messages.iter())
            .chain(result.new_messages[leading_system..].iter())
            .map(message_payload)
            .collect();
        serde_json::json!({
            "type": "agent_end",
            "messages": messages,
        })
    })
    .await;
    result
}
