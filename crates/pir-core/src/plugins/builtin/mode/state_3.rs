use super::*;

impl ModeState {
    /// Shared bounded nudge: one budget, one custom-message draft per boundary,
    /// capped below the host's continuation cap.
    pub(crate) fn gate_nudge(
        &self,
        payload: &Value,
        message: &str,
        custom_type: &str,
        unverified_message: &str,
    ) -> Option<Value> {
        if self.gate_nudges.load(Ordering::SeqCst) >= MAX_GATE_NUDGES {
            if self.phase() != Phase::Unverified {
                self.set_phase(Phase::Unverified);
                // A fresh UNVERIFIED is one failed task for D2b's sizing input;
                // the `before_agent_start` boundary settles it into the sidecar
                // (this function has no context to write with).
                self.unverified_counted.store(false, Ordering::SeqCst);
                self.journal_append(
                    JournalEvent::Phase {
                        phase: Phase::Unverified.label().to_owned(),
                    },
                    true,
                );
                self.notify_level(NotifyLevel::Warning, unverified_message);
            }
            // The evidence/reviewer gate is the mode's promise; a run that
            // exhausted it gets the delivery report with the reason and the
            // next step. `emit_delivery_report` dedupes per (generation,
            // verdict), so a repeated settle or a resumed already-Unverified
            // run does not duplicate it, while a run that never got its report
            // (e.g. the process died between the phase write and the report)
            // still emits it here.
            if self.active_definition().is_some_and(|definition| {
                definition.wants_settle_handler || definition.evidence.is_some()
            }) {
                let reason = self.unverified_reason(payload);
                self.emit_delivery_report(
                    payload,
                    delivery_report::Verdict::Unverified,
                    Some(reason),
                );
            }
            return None;
        }
        if self.gate_nudges.fetch_add(1, Ordering::SeqCst) == 0 {
            self.notify_level(NotifyLevel::Warning, message);
        }
        self.set_phase(Phase::Rework);
        let nudges = self.gate_nudges.load(Ordering::SeqCst);
        self.journal_append(
            JournalEvent::Gate {
                generation: self.worker_generation.load(Ordering::SeqCst),
                nudge: nudges,
                phase: Phase::Rework.label().to_owned(),
            },
            true,
        );
        Some(serde_json::json!({
            "continue": true,
            "entries": [{
                "type": "custom_message",
                "customType": custom_type,
                "content": message,
                "display": true,
            }],
        }))
    }

    /// Persist `UNVERIFIED` when the run ends in a phase that never verified.
    ///
    /// Every non-terminal phase is "the gate did not pass": `REWORK` is the
    /// gate asking for another turn (the host can settle there when it drops
    /// the gate's last continuation), and `PLANNING` / `DELEGATING` / `REVIEW`
    /// mean the run ended before the gate was even reachable — e.g. a foreman
    /// that refused to delegate and answered directly (measured: journal
    /// `PLANNING`, process exit 0, no report). The durable state must say so:
    /// both exit checks (the print host's phase cell and
    /// [`crate::foreman::unverified_exit_error`]) read the phase.
    ///
    /// A run paused on an approval is NOT finished — its phase must survive
    /// the shutdown so a resume starts where it stopped, so pending approvals
    /// opt out.
    pub(crate) fn finalize_open_gate(&self) {
        if !matches!(
            self.phase(),
            Phase::Planning | Phase::Delegating | Phase::Review | Phase::Rework
        ) {
            return;
        }
        if !self.pending_approvals().is_empty() {
            return;
        }
        let ended_in = self.phase().label().to_owned();
        self.set_phase(Phase::Unverified);
        self.journal_append(
            JournalEvent::Phase {
                phase: Phase::Unverified.label().to_owned(),
            },
            true,
        );
        // The delivery report is how a headless host states the verdict in
        // words. Give it its own reason instead of the payload-derived one:
        // no settle payload exists at shutdown, and the phase is the precise
        // fact. A plain `--check` run (no worker) has no report to emit and is
        // carried by the print host's exit code + stderr notice.
        self.emit_delivery_report(
            &Value::Null,
            delivery_report::Verdict::Unverified,
            Some(format!(
                "the run ended before the verification gate passed (phase {ended_in})"
            )),
        );
    }

    /// Rebuild the worker/reviewer state from the session transcript (the
    /// sidecar stores the mode; the transcript is the gate journal).
    pub(crate) fn reconstruct_gate(&self, context: &PluginContext) {
        self.reset_gate();
        // The transcript is classified the way the live plugin classified it:
        // the active mode's judge is the judge, everything else a worker.
        let judge = self.judge_agent();
        let judge = judge.as_str();
        let mut generation = 0u32;
        let mut last_reviewer = None;
        let mut last_worker = None;
        let Some(session) = context.session() else {
            return;
        };
        let mut scanned = false;
        if let Some(entries) = session.entries() {
            if entries.as_array().is_some() {
                for_each_transcript_message(&entries, |message| {
                    scan_subagent_calls_as(
                        message,
                        &mut generation,
                        &mut last_reviewer,
                        &mut last_worker,
                        judge,
                    );
                    scanned = true;
                });
            }
        }
        if generation == 0 && !scanned {
            // No host snapshot yet: read the session journal directly. The
            // entries snapshot is preferred because it already follows the
            // active branch; this fallback keeps resume working on a host
            // that has not pushed the snapshot.
            if let Some(path) = super::session_file_of(session) {
                if let Ok(journal) = std::fs::read_to_string(path.as_ref()) {
                    for line in journal.lines() {
                        let Ok(entry) = serde_json::from_str::<Value>(line) else {
                            continue;
                        };
                        if entry.get("type").and_then(Value::as_str) != Some("message") {
                            continue;
                        }
                        if let Some(message) = entry.get("message") {
                            scan_subagent_calls_as(
                                message,
                                &mut generation,
                                &mut last_reviewer,
                                &mut last_worker,
                                judge,
                            );
                        }
                    }
                }
            }
        }
        self.worker_generation.store(generation, Ordering::SeqCst);
        *self
            .last_worker_call_id
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = last_worker;
        *self
            .last_reviewer_call_id
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = last_reviewer;
        self.set_phase(if generation == 0 {
            Phase::Planning
        } else if self
            .last_reviewer_call_id
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .is_some()
        {
            Phase::Review
        } else {
            Phase::Delegating
        });
    }

    /// Restore the persisted mode and, for foreman, the durable gate state.
    pub(crate) fn restore_from_context(&self, context: &PluginContext) {
        self.refresh_mode_definitions();
        self.close_journal();
        // A rebind starts a new session's surface. Drop the previous session's
        // band cache so the dedupe in `refresh_foreman_band` cannot mistake a
        // new session's identical-looking state for an already-rendered one.
        *self
            .band_snapshot
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = panel::ForemanSnapshot::default();
        self.band_registered.store(false, Ordering::SeqCst);
        // The worker board, usage ledger and last delivery are per-session
        // surfaces too. A host reused across `new_session`/`switch` would
        // otherwise show the previous session's `Workers:`/`Usage:`/
        // `Last delivery:` rows until the next board mutation, and its next
        // report could even dedupe against the old generation.
        *self
            .workers
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Vec::new();
        *self
            .main_usage
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = journal::MainUsage::default();
        *self
            .last_report
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = None;
        *self
            .last_report_line
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = None;
        *self
            .report_generation
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = None;
        // A rebind means another session: a tool name from the previous one
        // says nothing about this one's run (a live run reports again).
        *self
            .running_tool
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = None;
        // The counts themselves are per-session too, and this cell gates the
        // band: leaving the previous session's `todos x/y` in place would show
        // another session's checklist until the new one reports. Today's bind
        // order re-subscribes this host before `builtin:todo` repaints (mode is
        // registered first), but that is an ordering dependency, not a
        // guarantee — a replay pushes on `on_session_context`, which can fire
        // in any order. Cleared here, the band simply starts without todos.
        *self
            .todo_progress
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = None;
        // The submitted plan text is per-session state too, and it is only
        // WRITTEN (into `journal_state`, hence into the next snapshot): a
        // rebind to a session with no journal never restores it, so a stale
        // copy would ride into the new session's journal the first time a
        // snapshot is taken. The sidecar is the durable record; this cell is
        // the live submission and belongs to the session that made it.
        *self
            .submitted_plan
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = None;
        // The execution contract and the approval queue are the strongest
        // per-session state this plugin holds: an approved plan gates every
        // turn with its own verification commands, and an approved worker
        // allowance admits a delegation. Neither may cross a rebind.
        //
        // This has to be unconditional and BEFORE the journal branch. The
        // no-journal path never restored a contract, so an old one survived
        // it; worse, its presence made the `!normal || contract` test below
        // take the `open_journal` arm, which skipped `clear_approvals()` — so
        // the previous session's whole approval queue and worker allowance
        // came along too. A fresh session then ran under another session's
        // approved plan (verified: its `<execution_contract>` section gated
        // the new session's first prompt).
        *self
            .active_contract
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = None;
        self.clear_approvals();
        let (mode, settings) = persisted_mode_settings(context);
        let journaled = context
            .session()
            .and_then(super::session_file_of)
            .and_then(|path| journal::read_state(path.as_ref()));
        if let Some(state) = journaled {
            self.restore_journal(state);
        } else {
            self.set_mode_silent(mode.clone());
            self.set_settings(settings);
            // The definition says what a restore looks like: a mode that gates
            // its own work rebuilds that gate from the transcript, anything
            // else starts clean at its declared entry phase.
            match self.definition(mode.label()) {
                Some(definition)
                    if definition.wants_settle_handler || definition.evidence.is_some() =>
                {
                    self.reconstruct_gate(context)
                }
                Some(definition) => {
                    self.reset_gate();
                    self.set_phase_silent(definition.initial_phase);
                }
                None => {
                    self.reset_gate();
                    self.set_phase_silent(Phase::Idle);
                }
            }
        }
        // A journal restored a mode by name, and the name may belong to a
        // plugin this build does not have (a resumed session whose extension
        // was unloaded, or a `plan`-only build reading a `foreman` journal).
        // `refresh_mode_definitions` above checked only what was in memory
        // *before* the replay, so the restored label has to be validated here
        // too — otherwise the session is "in" a mode with no definition, which
        // leaves every tool allowed and no gate installed.
        let restored = self.mode();
        if !restored.is_normal() && self.definition(restored.label()).is_none() {
            self.set_mode_silent(ModeId::normal());
            self.reset_gate();
            self.set_phase_silent(Phase::Idle);
            self.clear_approvals();
        }
        if !self.mode().is_normal() || self.active_contract().is_some() {
            self.open_journal(context);
        } else {
            self.clear_approvals();
        }
        self.expire_stale_approvals();
        // Restore the lane this session was routed to, and whether the human
        // chose the mode themselves. Always *replace* the live values: a plugin
        // rebound to a different session must not inherit the previous
        // session's lane. Auto selection is only disabled by a recorded user
        // choice — a lane the sizer chose in the previous process was not an
        // instruction, so a resumed task keeps the guarantee it started with.
        {
            let lane =
                persisted_lane(context).filter(|choice| self.knows_mode(choice.mode.label()));
            *self
                .chosen_lane
                .write()
                .unwrap_or_else(std::sync::PoisonError::into_inner) = lane;
        }
        if persisted_user_chose_mode(context) {
            self.note_user_chose_mode();
        } else {
            self.clear_user_chose_mode();
        }
        // A restored UNVERIFIED was already counted by the process that reached
        // it, so a resume must not count it again. `true` means "no pending
        // count"; the flag only flips to `false` on a fresh phase transition.
        self.unverified_counted.store(true, Ordering::SeqCst);
        self.refresh_status();
        self.refresh_approval_status();
        if let Some(message) = self.resume_transition_message() {
            self.set_pending_transition(message);
        }
        // A resumed session with a plan still awaiting a decision should put
        // the review surface in front of the user instead of making them
        // remember `ctrl+shift+n`.
        if let Some(context) = self.context() {
            if let Some(events) = context.events_arc() {
                if let Some(record) = self
                    .pending_approvals()
                    .into_iter()
                    .find(|record| record.kind == ApprovalKind::Plan)
                {
                    events.emit(
                        crate::plugins::builtin::mode::channels::PLAN_PANEL_OPEN_CHANNEL,
                        serde_json::json!({ "id": record.id, "source": "resume" }),
                    );
                }
            }
        }
    }

    /// A resumed model must not infer its state from old history. Tell it
    /// explicitly which mode is active and whether the approved contract is
    /// still open. Plain Normal sessions have nothing to announce.
    pub(crate) fn resume_transition_message(&self) -> Option<String> {
        let mode = self.mode();
        if let Some(definition) = self.definition(mode.label()) {
            if !definition.announce_on_resume {
                return None;
            }
            // The definition owns the wording: the host does not know what a
            // given mode asks of the model.
            return Some(format!(
                "SESSION RESUMED in {} mode. {}",
                mode.label(),
                definition.switch_message
            ));
        }
        // The baseline has nothing to announce unless an approved plan is still
        // open, which is the one piece of engine state a plain session carries.
        let contract = self.active_contract()?;
        if contract.plan.trim().is_empty() {
            return None;
        }
        Some(
            "SESSION RESUMED in normal mode with an approved plan still awaiting \
             verification. Continue that plan and run its verification command \
             before reporting done."
                .to_owned(),
        )
    }

    pub(crate) fn context(&self) -> Option<PluginContext> {
        self.context
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
    }

    pub(crate) fn set_context(&self, context: PluginContext) {
        *self
            .context
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(context);
    }

    pub(crate) fn session_identity(&self) -> (Option<String>, Option<PathBuf>) {
        (
            self.session_id
                .read()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .clone(),
            self.session_path
                .read()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .clone(),
        )
    }

    pub(crate) fn set_session_identity(&self, context: &PluginContext) {
        let (id, path) = context
            .session()
            .map(|session| {
                (
                    session.session_id().map(|id| id.to_string()),
                    super::session_file_of(session).map(|path| path.as_ref().to_path_buf()),
                )
            })
            .unwrap_or((None, None));
        *self
            .session_id
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = id;
        *self
            .session_path
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = path;
    }

    /// The live state the foreman panel and band render from, as pure data.
    ///
    /// The shapes live in `pir-builtin-mode` (`panel.rs`) so a front end that
    /// compiles without this builtin still has the text renderer; this method
    /// is the one place that gathers the engine-side state into it.
    pub(crate) fn foreman_snapshot(&self) -> panel::ForemanSnapshot {
        let lane = self.chosen_lane().map(|choice| panel::LaneLine {
            size: choice.size.label().to_owned(),
            reason: choice.reason.to_owned(),
        });
        let contract = self.plan_contract().is_some();
        let plan_surface = self
            .active_definition()
            .is_some_and(|definition| definition.accepts_plans)
            || contract;
        panel::ForemanSnapshot {
            mode: Some(self.mode()),
            phase: Some(self.phase()),
            settings: self.settings(),
            pending: self.pending_approvals(),
            lane,
            checks: self.declared_checks(),
            check_source: Some(self.check_source().as_str().to_owned()),
            // The mode's own promise, not the sidecar's presence: a plan-mode
            // session that has not submitted yet still opens the plan panel,
            // so the band must point at `ctrl+shift+n` from the first frame.
            accepts_plans: self
                .active_definition()
                .is_some_and(|definition| definition.accepts_plans),
            // An approved plan keeps its band while it executes in normal
            // mode: the checklist progress is the running work.
            contract,
            plan: plan_surface.then(|| self.plan_view()).flatten(),
            todo: *self
                .todo_progress
                .read()
                .unwrap_or_else(std::sync::PoisonError::into_inner),
            running_tool: self
                .running_tool
                .read()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .as_ref()
                .map(|(name, _)| name.clone()),
            worker_generation: self.worker_generation.load(Ordering::SeqCst),
            review_passed: self
                .review_passed_generation
                .read()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .is_some(),
            workers: self.workers(),
            usage: self.usage_line(),
            report: self.last_report_line(),
            delegates: self
                .active_definition()
                .is_some_and(|definition| definition.subagent == SubagentPolicy::Delegate),
        }
    }

    /// Publish the mode and phase cells, plus the dedicated foreman band.
    ///
    /// The band is published even when the host has no status service: it is a
    /// UI widget, and a host can bind `ui` without `status`. A host without
    /// either simply observes a no-op and the mode itself still works.
    pub(crate) fn refresh_status(&self) {
        let Some(context) = self.context() else {
            return;
        };
        if let Some(status) = context.status() {
            // The badge is the label the definition chose, upper-cased, so a
            // plugin-defined mode reads like the builtins always did.
            let mode = self.mode();
            let mode_text = self
                .definition(mode.label())
                .map(|_| format!("MODE: {}", mode.label().to_ascii_uppercase()));
            status.set_status(STATUS_KEY, mode_text.as_deref());
            let phase_text = if mode.is_normal() {
                // An approved plan keeps executing in Normal mode under a
                // verification contract; its gate phase must stay visible even
                // though the mode badge is gone.
                (self.active_contract().is_some() && self.phase() != Phase::Idle)
                    .then(|| format!("PHASE: {}", self.phase().label()))
            } else {
                Some(format!("PHASE: {}", self.phase().label()))
            };
            status.set_status(PHASE_STATUS_KEY, phase_text.as_deref());
        }
        self.refresh_foreman_band(&context);
    }

    /// Keep the dedicated foreman band in step with the mode state.
    ///
    /// The footer already carries `MODE:`/`PHASE:` as generic statuses; the
    /// band is the mode-specific surface the user asked for: one line under
    /// the editor naming the mode, the phase, the routing settings, the
    /// pending-approval count and the key that opens the full panel.
    ///
    /// A `WidgetFactory` (not static text) because the band must fit the
    /// terminal: static lines are padded to width but never clipped, so a
    /// long settings row would shove the dock's layout on a narrow terminal.
    /// The factory receives the real width every render and clips to it.
    ///
    /// `None` mode: the widget is cleared, so a plain normal session grows no
    /// row; a normal session with something to say (a lane, checks, an
    /// approval, todo progress, a running tool, a plan contract) keeps a
    /// lightweight row instead.
    pub(crate) fn refresh_foreman_band(&self, context: &PluginContext) {
        let Some(ui) = context.ui() else {
            return;
        };
        let next = self.foreman_snapshot();
        // `is_active` covers a non-normal mode and an approved plan
        // executing in normal mode; `normal_has_content` covers the baseline
        // session's own facts (lane/checks/approvals/todos/running tool).
        let active = next.is_active() || next.normal_has_content();
        let registered = self.band_registered.load(Ordering::SeqCst);
        {
            let mut current = self
                .band_snapshot
                .write()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            // A change in either the data or the registration state needs a
            // push. An unchanged normal snapshot needs none: the band is
            // already absent, and re-clearing would leak a second removal
            // notification into the host's queue.
            if *current == next && registered == active {
                return;
            }
            *current = next;
        }
        if !active {
            ui.clear_widget(FOREMAN_BAND_WIDGET_KEY);
            self.band_registered.store(false, Ordering::SeqCst);
            return;
        }
        ui.set_widget(
            FOREMAN_BAND_WIDGET_KEY,
            Arc::new(ForemanBandWidget {
                snapshot: Arc::clone(&self.band_snapshot),
            }),
            WidgetPlacement::BelowEditor,
        );
        self.band_registered.store(true, Ordering::SeqCst);
    }

    pub(crate) fn notify(&self, message: &str) {
        self.notify_level(NotifyLevel::Info, message);
    }

    pub(crate) fn notify_level(&self, level: NotifyLevel, message: &str) {
        let Some(context) = self.context() else {
            return;
        };
        let Some(ui) = context.ui() else {
            return;
        };
        ui.notify(level, message);
    }

    /// Publish a verification note where a UI-less host can still read it.
    ///
    /// `notify_level` needs a UI, and `pir print` has none, so a warning that
    /// only went to `notify` disappeared on exactly the host where the
    /// fabricated-pass risk is highest (a one-shot run has no human watching
    /// the turns). The status cell is bound on both hosts (`PrintStatusService`
    /// exists for this reason) and is what the print host reads afterwards.
    pub(crate) fn publish_verification_note(&self, note: &str) {
        let Some(context) = self.context() else {
            return;
        };
        let Some(status) = context.status() else {
            return;
        };
        status.set_status(VERIFICATION_NOTE_STATUS_KEY, Some(note));
    }

    /// The commands the delivery report checks its evidence against: the
    /// session's declared checks, or an active plan contract's verification
    /// commands when the foreman runs under one.
    /// The commands the delivery report checks its evidence against: an
    /// active contract's verification commands when the run is gated by one
    /// (that is what the gate actually verified), else the session's declared
    /// checks.
    pub(crate) fn report_checks(&self) -> Vec<String> {
        if let Some(commands) = self
            .active_contract()
            .and_then(|contract| contract.verification)
            .map(|verification| verification.commands().to_vec())
            .filter(|commands| !commands.is_empty())
        {
            return commands;
        }
        self.declared_checks()
    }

    /// The evidence baseline of the active contract (call-id hashes that
    /// predate approval), when one is armed.
    pub(crate) fn report_baseline(&self) -> Option<Vec<u64>> {
        self.active_contract()
            .and_then(|contract| contract.evidence_baseline)
    }

    /// Why a foreman run ended UNVERIFIED, as one short sentence.
    pub(crate) fn unverified_reason(&self, payload: &Value) -> String {
        let generation = self.worker_generation.load(Ordering::SeqCst);
        let worker_call = self
            .last_worker_call_id
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone();
        if let Some(call_id) = worker_call.as_deref() {
            if worker_failed(payload, call_id) {
                return match worker_failure_detail(payload, call_id) {
                    Some(detail) => format!("worker failed: {detail}"),
                    None => "worker failed or was aborted".to_owned(),
                };
            }
        }
        // A recorded submission is authoritative: if the run still ended
        // unverified with one on file, either the model submitted FAIL or the
        // judge call it relies on never succeeded.
        if let Some(record) = self.evidence_snapshot() {
            // A `pass` that was held back by its own citations is the most
            // specific reason available: name the rows that did not hold.
            let failing: Vec<String> = record
                .checks
                .iter()
                .filter_map(|check| {
                    check
                        .failure()
                        .map(|reason| format!("{} ({reason})", check.claim))
                })
                .collect();
            if record.pass && !failing.is_empty() {
                return format!(
                    "submitted evidence PASS rests on checks that do not hold: {}",
                    failing.join("; ")
                );
            }
            return if record.pass {
                "submitted evidence PASS without a successful judge call".to_owned()
            } else {
                format!("evidence FAIL — {}", record.summary)
            };
        }
        let reviewer_call = self
            .last_reviewer_call_id
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone();
        if let Some(call_id) = reviewer_call.as_deref() {
            if let Some(text) = reviewer_text(payload, call_id) {
                if !verdict_is_pass(&text) {
                    let evidence = reviewer_evidence(&text).evidence;
                    return if evidence.is_empty() {
                        "reviewer did not PASS".to_owned()
                    } else {
                        format!("reviewer FAIL — {evidence}")
                    };
                }
            }
        }
        if reviewer_call.is_none() {
            return format!(
                "no independent reviewer PASS after {} nudges (worker generation {generation})",
                self.gate_nudges.load(Ordering::SeqCst)
            );
        }
        if self.gate_nudges.load(Ordering::SeqCst) >= MAX_GATE_NUDGES {
            return format!(
                "reviewer gate exhausted after {MAX_GATE_NUDGES} nudges — no independent reviewer \
                 PASS"
            );
        }
        format!("no independent reviewer PASS (worker generation {generation})")
    }
    /// Build and publish the delivery report once per worker generation.
    ///
    /// The report is computed from the settle payload (tool results, changed
    /// files, reviewer verdict/evidence, declared checks) plus the live
    /// usage ledger. It is stored for `/foreman report`, journaled so a resume
    /// still has it, and posted as a notice for an interactive host.
    pub(crate) fn emit_delivery_report(
        &self,
        payload: &Value,
        verdict: delivery_report::Verdict,
        reason: Option<String>,
    ) {
        let generation = self.worker_generation.load(Ordering::SeqCst);
        if generation == 0 {
            // No delegated worker: there is nothing to report on (a contract
            // completion in Normal mode has its own verification record).
            return;
        }
        {
            let mut last = self
                .report_generation
                .write()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if *last == Some((generation, verdict)) {
                return;
            }
            *last = Some((generation, verdict));
        }
        let commands = self.report_checks();
        let baseline = self.report_baseline();
        let judge_agent = self.judge_agent();
        let mut collected =
            collect_report_evidence(payload, &commands, baseline.as_deref(), &judge_agent);
        // A recorded `submit_evidence` submission is the authoritative verdict:
        // it names the mode's own judge instead of assuming `reviewer`, and its
        // summary is the evidence line. Without a submission the payload-derived
        // reviewer line (legacy modes, or a run that never submitted) stands.
        if let Some(evidence) = self.evidence_snapshot() {
            let visual = collected
                .reviewer
                .as_ref()
                .map(|reviewer| reviewer.visual.clone())
                .unwrap_or_else(|| "not_checked".to_owned());
            collected.reviewer = Some(delivery_report::ReviewerLine {
                pass: evidence.pass,
                evidence: evidence.summary,
                visual,
            });
            // Each cited claim is one row of the existing `Checks:` line, with
            // the verdict the settle gate gave it. Rows the gate has not
            // graded yet (a `fail`, or a run that never reached the gate)
            // read as not run rather than guessed at.
            for check in &evidence.checks {
                collected.checks.push(delivery_report::CheckLine {
                    command: check.claim.clone(),
                    result: match &check.verdict {
                        Some(Ok(())) => "passed",
                        Some(Err(_)) => "failed",
                        None => "not_run",
                    }
                    .to_owned(),
                });
            }
        }
        let workers = if collected.workers.is_empty() {
            self.workers()
        } else {
            collected.workers
        };
        let main = self.main_usage();
        let (context_tokens, context_window) = self.context_usage();
        let usage = usage_line_from(&workers, main, context_tokens, context_window);
        let reason = match verdict {
            delivery_report::Verdict::Unverified => {
                Some(reason.unwrap_or_else(|| "the run did not verify".to_owned()))
            }
            delivery_report::Verdict::Verified => None,
        };
        let report = delivery_report::DeliveryReport {
            verdict,
            changed_files: collected.changed_files,
            reported_files: collected.reported_files,
            reviewer: collected.reviewer,
            checks: collected.checks,
            worktrees: collected.worktrees,
            workers,
            usage,
            reason,
            next_step: delivery_report::DeliveryReport::default_next_step(verdict).to_owned(),
        };
        let text = report.render();
        *self
            .last_report
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(text.clone());
        *self
            .last_report_line
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner) =
            Some(delivery_report::report_line(&report));
        self.journal_append(
            JournalEvent::Report {
                generation,
                verdict: verdict.as_str().to_owned(),
                text: text.clone(),
                main_usage: main,
            },
            false,
        );
        self.notify_level(NotifyLevel::Info, &text);
        self.refresh_status();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// V5-001: a run that ends while the gate is open must persist UNVERIFIED.
    /// Leaving `REWORK` made the exit checks read a truncated gate as success
    /// (measured: journal phase REWORK, process exit 0).
    #[test]
    fn an_open_gate_finalizes_as_unverified() {
        let state = ModeState::new();
        state.set_phase_silent(Phase::Rework);
        state.finalize_open_gate();
        assert_eq!(state.phase(), Phase::Unverified);
    }

    /// The pass path is unchanged: a VERIFIED phase is never rewritten.
    #[test]
    fn a_verified_run_is_not_rewritten_by_finalize() {
        let state = ModeState::new();
        state.set_phase_silent(Phase::Verified);
        state.finalize_open_gate();
        assert_eq!(state.phase(), Phase::Verified);
    }

    /// V5-009: a run that ended before it ever delegated (PLANNING) is not
    /// verified work. Leaving the phase made `foreman run` exit 0 with no
    /// report.
    #[test]
    fn a_run_that_never_delegated_finalizes_as_unverified() {
        let state = ModeState::new();
        state.set_phase_silent(Phase::Planning);
        state.finalize_open_gate();
        assert_eq!(state.phase(), Phase::Unverified);
    }

    /// A run paused on an approval is not finished: its phase must survive so
    /// a resume starts where it stopped.
    #[test]
    fn a_paused_run_keeps_its_phase() {
        let state = ModeState::new();
        state.set_phase_silent(Phase::Delegating);
        state.request_approval(
            "call-worker",
            &serde_json::json!({ "task": "write the file" }),
        );
        state.finalize_open_gate();
        assert_eq!(state.phase(), Phase::Delegating);
    }
}
