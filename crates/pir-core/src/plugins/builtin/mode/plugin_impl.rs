use super::*;

impl ModePlugin {
    /// One nudge when a plan-mode run wrote a plan as prose instead of calling
    /// `submit_plan`. Capped per user prompt (`plan_prose_nudges`), and skipped
    /// as soon as the run submitted (even if the user then denied it).
    pub(crate) fn maybe_nudge_prose_plan(&self, event: &PluginEvent<'_>) {
        let Some(definition) = self.state.active_definition() else {
            return;
        };
        if !definition.accepts_plans {
            return;
        }
        if self
            .state
            .plan_submit_seen
            .load(std::sync::atomic::Ordering::SeqCst)
        {
            return;
        }
        if self
            .state
            .plan_prose_nudges
            .load(std::sync::atomic::Ordering::SeqCst)
            >= 1
        {
            return;
        }
        let Some(text) = last_assistant_text(event.payload.get("messages")) else {
            return;
        };
        if !looks_like_plan(&text) {
            return;
        }
        let Some(messages) = self
            .state
            .context()
            .and_then(|context| context.messages_arc())
        else {
            return;
        };
        self.state
            .plan_prose_nudges
            .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        messages.send_message(
            CustomMessage::new(
                "plan_prose_nudge",
                serde_json::json!(
                    "PLAN MODE: your last reply contains a plan but was not submitted for \
                     approval. Call `submit_plan` now with the full plan text, `tasks` (each \
                     with an optional `acceptance` check), and `verification` commands. Do not \
                     implement anything yet."
                ),
            ),
            SendMessageOptions {
                trigger_turn: Some(true),
                deliver_as: Some(DeliverAs::FollowUp),
            },
        );
    }

    pub(crate) fn new() -> Self {
        Self {
            info: crate::plugins::builtin::builtin_plugin_info(PLUGIN_NAME),
            state: Arc::new(ModeState::new()),
            #[cfg(feature = "plan")]
            plan_bus: std::sync::Mutex::new(None),
            #[cfg(feature = "plan")]
            plan_progress_bus: std::sync::Mutex::new(None),
            #[cfg(feature = "plan")]
            plan_toggle_bus: std::sync::Mutex::new(None),
            #[cfg(feature = "todo")]
            todo_bus: std::sync::Mutex::new(None),
            #[cfg(feature = "plan")]
            plan_cancel_bus: std::sync::Mutex::new(None),
            subagent_bus: std::sync::Mutex::new(None),
        }
    }

    /// Test probe: live approval records (one per stable id). The journal is
    /// the durable history; this guards the in-memory one-record-per-id rule.
    #[doc(hidden)]
    pub fn approval_record_count_for_tests(&self) -> usize {
        self.state.approvals().len()
    }

    /// Test probe: `(id, task subjects)` for the live pending plan records.
    /// Pins that a pending resubmission updates the record together with the
    /// on-disk sidecar `plan_step` validates against.
    #[doc(hidden)]
    pub fn pending_plan_tasks_for_tests(&self) -> Vec<(String, Vec<String>)> {
        self.state
            .pending_approvals()
            .into_iter()
            .filter(|record| record.kind == pir_builtin_mode::ApprovalKind::Plan)
            .map(|record| {
                (
                    record.id,
                    record
                        .tasks
                        .iter()
                        .map(|task| task.subject.clone())
                        .collect(),
                )
            })
            .collect()
    }

    /// Subscribe to the subagent activity board's progress channel.
    ///
    /// The board owns the live runs; the foreman band and panel are a second
    /// view of the same rows. Re-subscribing on every bind replaces the old
    /// session's callback (same rule as the plan/todo buses).
    pub(crate) fn subscribe_subagent_bus(&self, ctx: &PluginContext) {
        let Some(events) = ctx.events_arc() else {
            return;
        };
        if let Some(old) = self
            .subagent_bus
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .take()
        {
            old.cancel();
        }
        let state = Arc::clone(&self.state);
        let subscription = events.subscribe(
            crate::plugins::subagent::SUBAGENTS_PROGRESS_CHANNEL,
            Arc::new(move |data| {
                let workers = parse_worker_lines(data);
                let changed = {
                    let mut current = state
                        .workers
                        .write()
                        .unwrap_or_else(std::sync::PoisonError::into_inner);
                    if *current == workers {
                        false
                    } else {
                        *current = workers;
                        true
                    }
                };
                if changed {
                    state.refresh_status();
                }
            }),
        );
        *self
            .subagent_bus
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(subscription);
    }

    /// Register native message renderers for the gate notices, so a live TUI
    /// shows a readable card instead of `[foreman_gate]` plus a JSON dump.
    pub(crate) fn register_message_renderers(&self, ctx: &PluginContext) {
        let Some(renderers) = ctx.renderers_arc() else {
            return;
        };
        renderers.register_message(
            GATE_CUSTOM_TYPE,
            Arc::new(GateMessageRenderer {
                fallback_title: "Foreman gate",
            }),
        );
        renderers.register_message(
            VERIFICATION_GATE_CUSTOM_TYPE,
            Arc::new(GateMessageRenderer {
                fallback_title: "Execution contract",
            }),
        );
        renderers.register_message(
            REPORT_CUSTOM_TYPE,
            Arc::new(GateMessageRenderer {
                fallback_title: "Foreman report",
            }),
        );
    }

    /// Subscribe to the plan plugin's bus channels.
    ///
    /// The plan panel is `builtin:plan`'s surface, but the approval queue and
    /// the session mode are this plugin's state. A one-message bus keeps the
    /// decision semantics here (`decide_approval` + `apply_decision`) instead
    /// of teaching the plan plugin to rewrite journal and mode state.
    ///
    /// Re-subscribing on every bind is deliberate: the event bus is
    /// per-session and the old subscription points at a dead context.
    #[cfg(feature = "plan")]
    pub(crate) fn subscribe_plan_bus(&self, ctx: &PluginContext) {
        let Some(events) = ctx.events_arc() else {
            return;
        };
        // A rebind replaces the previous session's callbacks: leaving them in
        // place would deliver every decision twice (once with a dead context
        // and once with the live one).
        for slot in [
            &self.plan_bus,
            &self.plan_progress_bus,
            &self.plan_toggle_bus,
            &self.plan_cancel_bus,
        ] {
            if let Some(old) = slot
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .take()
            {
                old.cancel();
            }
        }
        // Decision channel.
        let state = Arc::clone(&self.state);
        let decision = events.subscribe(
            crate::plugins::builtin::mode::channels::PLAN_DECISION_CHANNEL,
            Arc::new(move |data| {
                let Some(id) = data.get("id").and_then(Value::as_str) else {
                    return;
                };
                let approved = data
                    .get("approved")
                    .and_then(Value::as_bool)
                    .unwrap_or(false);
                let feedback = data.get("feedback").and_then(Value::as_str);
                let delegate = data
                    .get("delegate")
                    .and_then(Value::as_bool)
                    .unwrap_or(false);
                // A plan decision may only settle a plan. The id spaces are
                // disjoint (`p…` vs worker ids) but a bus message is
                // cross-plugin input: check BEFORE deciding, or a forged id
                // could approve a worker and then be ignored here.
                let is_plan = state
                    .pending_approvals()
                    .iter()
                    .any(|record| record.id == id && record.kind == ApprovalKind::Plan);
                if !is_plan {
                    return;
                }
                let messages = state.context().and_then(|context| context.messages_arc());
                if let Some(record) = state.decide_approval(id, approved) {
                    apply_decision(
                        &state,
                        messages.as_deref(),
                        &record,
                        approved,
                        feedback,
                        delegate,
                    );
                }
            }),
        );
        *self
            .plan_bus
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(decision);
        // Progress channel: the band/footer read the sidecar, so a repaint is
        // all that is needed.
        let progress_state = Arc::clone(&self.state);
        let progress = events.subscribe(
            crate::plugins::builtin::mode::channels::PLAN_PROGRESS_CHANNEL,
            Arc::new(move |_| {
                progress_state.refresh_status();
                progress_state.refresh_approval_status();
            }),
        );
        *self
            .plan_progress_bus
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(progress);
        // One-key toggle: the plan plugin knows the chord, this plugin owns
        // the mode, so the decision belongs here.
        let toggle_state = Arc::clone(&self.state);
        let toggle = events.subscribe(
            crate::plugins::builtin::mode::channels::PLAN_TOGGLE_CHANNEL,
            Arc::new(move |payload| {
                // `target` states the direction (`/plan enter|exit`); an
                // empty payload toggles from the current mode (`/plan`,
                // alt+m).
                let target = match payload.get("target").and_then(Value::as_str) {
                    Some("plan") => ModeId::new("plan"),
                    Some("normal") => ModeId::normal(),
                    _ => {
                        if toggle_state.mode().label() == "plan" {
                            ModeId::normal()
                        } else {
                            ModeId::new("plan")
                        }
                    }
                };
                let outcome = if toggle_state.knows_mode(target.label()) {
                    Some(user_mode_switch(&toggle_state, target, false))
                } else {
                    None
                };
                if let Some(ui) = toggle_state.context().and_then(|context| context.ui_arc()) {
                    match outcome {
                        Some(outcome) => {
                            if let Some(message) = outcome.error {
                                ui.notify(NotifyLevel::Info, &message);
                            }
                        }
                        None => ui.notify(
                            NotifyLevel::Warning,
                            "Plan mode is not defined in this host.",
                        ),
                    }
                }
            }),
        );
        *self
            .plan_toggle_bus
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(toggle);
        // Contract cancellation: the plan plugin's `/plan clear --force` asks
        // this host to abandon the approved plan's contract (the state, the
        // journal line, and the phase all live here). Only the contract whose
        // approval id matches is cancelled — a forged id must not drop a run's
        // gate.
        let cancel_state = Arc::clone(&self.state);
        let cancel = events.subscribe(
            crate::plugins::builtin::mode::channels::PLAN_CANCEL_CHANNEL,
            Arc::new(move |data| {
                let Some(id) = data.get("id").and_then(Value::as_str) else {
                    return;
                };
                let reason = data.get("reason").and_then(Value::as_str);
                cancel_active_contract(&cancel_state, id, reason);
            }),
        );
        *self
            .plan_cancel_bus
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(cancel);
    }

    /// Subscribe to the todo builtin's progress channel.
    ///
    /// The normal band renders `todos x/y`, and the todo store lives in
    /// `builtin:todo` — this host never reads it directly. The payload is a
    /// whole snapshot (`{done,total,inProgress}`), so a dropped message cannot
    /// make the band drift: the next report overwrites the cell.
    ///
    /// Re-subscribing on every bind is deliberate (same reason as
    /// [`Self::subscribe_plan_bus`]: the bus is per-session).
    #[cfg(feature = "todo")]
    pub(crate) fn subscribe_todo_bus(&self, ctx: &PluginContext) {
        let Some(events) = ctx.events_arc() else {
            return;
        };
        if let Some(old) = self
            .todo_bus
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .take()
        {
            old.cancel();
        }
        let state = Arc::clone(&self.state);
        let subscription = events.subscribe(
            crate::plugins::builtin::todo::TODOS_PROGRESS_CHANNEL,
            Arc::new(move |data| {
                let total = data.get("total").and_then(Value::as_u64).unwrap_or(0) as usize;
                let done = data.get("done").and_then(Value::as_u64).unwrap_or(0) as usize;
                let in_progress =
                    data.get("inProgress").and_then(Value::as_u64).unwrap_or(0) as usize;
                let line = panel::TodoLine {
                    done,
                    total,
                    in_progress,
                };
                *state
                    .todo_progress
                    .write()
                    .unwrap_or_else(std::sync::PoisonError::into_inner) =
                    line.is_visible().then_some(line);
                state.refresh_status();
            }),
        );
        *self
            .todo_bus
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(subscription);
    }
}
