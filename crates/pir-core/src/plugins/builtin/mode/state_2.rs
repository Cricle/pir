use super::*;

impl ModeState {
    pub(crate) fn expire_stale_approvals(&self) {
        let now = now_ms();
        let mut expired = Vec::new();
        {
            let mut approvals = self
                .approvals
                .write()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            for record in approvals.iter_mut() {
                if record.is_expired_at(now) {
                    record.state = ApprovalState::Expired;
                    expired.push(record.clone());
                }
            }
        }
        for record in expired {
            self.journal_append(
                JournalEvent::Approval {
                    id: record.id,
                    call: record.call,
                    state: ApprovalState::Expired.label().to_owned(),
                    summary: record.summary,
                    kind: record.kind,
                    plan: record.plan,
                    verification: record.verification,
                    tasks: record.tasks,
                    created_at_ms: record.created_at_ms,
                },
                true,
            );
        }
        self.refresh_approval_status();
    }

    /// Consume the bound allowance only when the current delegation's approval
    /// id is one that was approved. A mismatched task never consumes another
    /// task's authorization; each approved id is consumed exactly once.
    pub(crate) fn take_allow_for(&self, id: &str) -> bool {
        let consumed = self
            .allow_next_worker_ids
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .remove(id);
        if consumed {
            // Persist the consumption before the worker runs: an in-memory-only
            // removal is re-armed by the old Approved snapshot after a crash.
            self.journal_append(JournalEvent::AllowanceConsumed { id: id.to_owned() }, true);
        }
        consumed
    }

    /// Add one assistant turn's usage to the main-agent ledger and journal the
    /// absolute total (a replay keeps the newest instead of double-counting).
    pub(crate) fn add_main_usage(
        &self,
        input: u64,
        output: u64,
        cache_read: u64,
        cache_write: u64,
        cost: f64,
    ) {
        let total = {
            let mut usage = self
                .main_usage
                .write()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            usage.add(input, output, cache_read, cache_write, cost);
            *usage
        };
        self.journal_append(JournalEvent::Usage { main_usage: total }, false);
    }

    pub(crate) fn main_usage(&self) -> journal::MainUsage {
        *self
            .main_usage
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    pub(crate) fn workers(&self) -> Vec<panel::WorkerLine> {
        self.workers
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
    }

    pub(crate) fn last_report(&self) -> Option<String> {
        self.last_report
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
    }

    pub(crate) fn last_report_line(&self) -> Option<panel::ReportLine> {
        self.last_report_line
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
    }

    /// The session's context usage, when the host reports one.
    pub(crate) fn context_usage(&self) -> (Option<u64>, Option<u64>) {
        let Some(context) = self.context() else {
            return (None, None);
        };
        let Some(session) = context.session() else {
            return (None, None);
        };
        let Some(snapshot) = session.snapshot() else {
            return (None, None);
        };
        (snapshot.context_tokens, snapshot.context_window)
    }

    /// The token/cost/context usage line the panel and report show: workers
    /// (from the live activity board) plus the main agent's own spend.
    pub(crate) fn usage_line(&self) -> panel::UsageLine {
        let workers = self.workers();
        let main = self.main_usage();
        let (context_tokens, context_window) = self.context_usage();
        usage_line_from(&workers, main, context_tokens, context_window)
    }

    pub(crate) fn journal_state(&self) -> JournalState {
        JournalState {
            mode: self.mode(),
            phase: self.phase(),
            generation: self.worker_generation.load(Ordering::SeqCst),
            last_worker_call: self
                .last_worker_call_id
                .read()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .clone(),
            reviewer: self
                .last_reviewer_call_id
                .read()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .clone(),
            nudges: self.gate_nudges.load(Ordering::SeqCst),
            settings: self.settings(),
            approvals: self.approvals(),
            review_passed_generation: *self
                .review_passed_generation
                .read()
                .unwrap_or_else(std::sync::PoisonError::into_inner),
            allow_next_worker: !self
                .allow_next_worker_ids
                .read()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .is_empty(),
            // Both allowance fields must be deterministic: HashSet iteration
            // order is random, so take the first of the SORTED ids for the
            // legacy single-id mirror too.
            allow_next_worker_id: {
                let guard = self
                    .allow_next_worker_ids
                    .read()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                let mut ids: Vec<&String> = guard.iter().collect();
                ids.sort();
                ids.first().map(|id| (*id).clone())
            },
            allow_next_worker_ids: {
                let mut ids: Vec<String> = self
                    .allow_next_worker_ids
                    .read()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .iter()
                    .cloned()
                    .collect();
                ids.sort();
                ids
            },
            submitted_plan: self
                .submitted_plan
                .read()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .clone(),
            active_contract: self.active_contract(),
            verification_passed_id: self.verification_passed_id(),
            verified_call: self.verified_call(),
            main_usage: self.main_usage(),
            last_report: self.last_report(),
            last_report_generation: self
                .report_generation
                .read()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .map(|(generation, _)| generation),
        }
    }

    pub(crate) fn open_journal(&self, context: &PluginContext) {
        if self
            .journal
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .is_some()
        {
            return;
        }
        let Some(session) = context.session() else {
            return;
        };
        let Some(path) = session.session_path() else {
            return;
        };
        match journal::ForemanJournal::open(path.as_ref()) {
            Ok(journal) => {
                *self
                    .journal
                    .write()
                    .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(journal);
            }
            Err(error) => crate::ext_diag!(
                "[mode] failed to open foreman journal {}: {error}",
                path.display()
            ),
        }
    }

    pub(crate) fn close_journal(&self) {
        *self
            .journal
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = None;
    }

    pub(crate) fn restore_journal(&self, state: JournalState) {
        // Every assignment below is part of one restore; publish once the
        // whole journal is in place (the caller does the refresh).
        self.set_mode_silent(state.mode);
        self.set_settings(state.settings);
        self.set_phase_silent(state.phase);
        self.worker_generation
            .store(state.generation, Ordering::SeqCst);
        *self
            .last_worker_call_id
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = state.last_worker_call;
        *self
            .last_reviewer_call_id
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = state.reviewer;
        self.gate_nudges.store(state.nudges, Ordering::SeqCst);
        *self
            .review_passed_generation
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = state.review_passed_generation;
        *self
            .approvals
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = state.approvals;
        *self
            .allow_next_worker_ids
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = {
            let mut ids: std::collections::HashSet<String> =
                state.allow_next_worker_ids.iter().cloned().collect();
            // The pre-ids wire shape carries one boolean allowance and no id.
            // Dropping it on restore re-queued a worker the user had already
            // admitted once, blocking the run on a decision already made. The
            // id such a boolean stood for is the one the journal last named.
            if ids.is_empty() && state.allow_next_worker {
                if let Some(id) = state.allow_next_worker_id.clone() {
                    ids.insert(id);
                }
            }
            ids
        };
        *self
            .submitted_plan
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = state.submitted_plan;
        *self
            .active_contract
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = state.active_contract;
        *self
            .verification_passed_id
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = state.verification_passed_id;
        *self
            .verified_call
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = state.verified_call;
        *self
            .main_usage
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = state.main_usage;
        *self
            .last_report_line
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner) =
            state.last_report.as_deref().and_then(report_line_from_text);
        *self
            .report_generation
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner) =
            state.last_report_generation.and_then(|generation| {
                state
                    .last_report
                    .as_deref()
                    .and_then(report_verdict_from_text)
                    .map(|verdict| (generation, verdict))
            });
        *self
            .last_report
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = state.last_report;
    }

    pub(crate) fn refresh_approval_status(&self) {
        let pending_all = self.pending_approvals();
        let pending = pending_all.len();
        let Some(context) = self.context() else {
            return;
        };
        // One cell, one number: the footer's `APPROVALS:` is the record. A
        // separate static badge painted the same count one row above it, and
        // three lines said the same thing. The band names the *action*
        // (`/approvals`) instead; when the queue empties it drops that segment.
        if let Some(status) = context.status() {
            let text = (pending > 0).then(|| format!("APPROVALS: {pending}"));
            status.set_status(APPROVALS_STATUS_KEY, text.as_deref());
        }
        // The band's `/approvals` segment moves with this counter, and the
        // approval queue changes outside `refresh_status`'s other callers.
        self.refresh_foreman_band(&context);
    }

    /// Clear all worker/reviewer tracking and the nudge budget.
    pub(crate) fn reset_gate(&self) {
        self.worker_generation.store(0, Ordering::SeqCst);
        self.gate_nudges.store(0, Ordering::SeqCst);
        // A reset starts a new gate; a report deduped against generation 0
        // from the previous run must not suppress this one.
        *self
            .report_generation
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = None;
        *self
            .last_worker_call_id
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = None;
        *self
            .review_passed_generation
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = None;
        *self
            .last_reviewer_call_id
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = None;
        // Gate state belongs to the run that was interrupted by the mode
        // switch; clear it (the contract itself, if any, is handled by the
        // caller).
        *self
            .verification_passed_id
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = None;
        *self
            .verified_call
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = None;
    }

    /// Record one `subagent` tool call. Worker calls start a new generation
    /// (invalidating any earlier PASS); reviewer calls remember their call id.
    pub(crate) fn record_subagent_agents(&self, call_id: Option<&str>, agents: &[String]) {
        let has_worker = pir_builtin_mode::has_worker(agents);
        let has_reviewer = pir_builtin_mode::has_reviewer(agents);
        if has_worker {
            self.worker_generation.fetch_add(1, Ordering::SeqCst);
            self.gate_nudges.store(0, Ordering::SeqCst);
            *self
                .last_worker_call_id
                .write()
                .unwrap_or_else(std::sync::PoisonError::into_inner) =
                call_id.filter(|id| !id.is_empty()).map(str::to_owned);
            *self
                .review_passed_generation
                .write()
                .unwrap_or_else(std::sync::PoisonError::into_inner) = None;
            *self
                .last_reviewer_call_id
                .write()
                .unwrap_or_else(std::sync::PoisonError::into_inner) = None;
            *self
                .report_generation
                .write()
                .unwrap_or_else(std::sync::PoisonError::into_inner) = None;
            self.set_phase(Phase::Delegating);
        }
        if has_reviewer && !has_worker {
            // A fresh reviewer delegation supersedes any earlier PASS for the
            // current generation: the new verdict (which may be FAIL/errored)
            // must be authoritative at the settle gate. Without this, a second
            // reviewer that fails is masked by the first one's PASS.
            //
            // A call that mixes worker and reviewer agents cannot verify
            // itself: both share one toolCallId, so a PASS could cover work
            // that ran concurrently (parallel) or after it (chain). Requiring
            // a separate reviewer call matches the documented foreman
            // contract in `foreman::FOREMAN_PROMPT`.
            *self
                .review_passed_generation
                .write()
                .unwrap_or_else(std::sync::PoisonError::into_inner) = None;
            if let Some(call_id) = call_id.filter(|call_id| !call_id.is_empty()) {
                *self
                    .last_reviewer_call_id
                    .write()
                    .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(call_id.to_owned());
            }
            self.set_phase(Phase::Review);
        }
        let settings = self.settings();
        self.journal_append(
            JournalEvent::Delegation {
                call: call_id.unwrap_or_default().to_owned(),
                agents: agents.to_vec(),
                executor: settings.router.label().to_owned(),
                worktree: settings.worktree && has_worker,
            },
            false,
        );
        self.journal_maybe_compact();
    }

    /// Ask for one more turn when a settled run has not met its completion
    /// contract. Two independent gates share the same 3-nudge budget:
    ///   - Foreman: a worker exists but the reviewer result is missing/FAIL.
    ///   - Plan contract: an approved plan with verification criteria but no
    ///     successful verification tool result.
    ///
    /// A plain Normal run with no contract is never gated.
    pub(crate) fn gate_continuation(&self, payload: &Value) -> Option<Value> {
        let mode = self.mode();
        if self
            .definition(mode.label())
            .is_some_and(|definition| definition.wants_settle_handler)
        {
            return self.foreman_gate_continuation(payload);
        }
        if mode.is_normal() {
            return self.contract_gate_continuation(payload);
        }
        None
    }

    /// Foreman reviewer gate (unchanged semantics).
    pub(crate) fn foreman_gate_continuation(&self, payload: &Value) -> Option<Value> {
        if self.worker_generation.load(Ordering::SeqCst) == 0 {
            return None;
        }
        // A failed/aborted worker is never verifiable, even if a reviewer was
        // (incorrectly) asked; delegate a fix instead of accepting the run.
        let worker_call_id = self
            .last_worker_call_id
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone();
        if worker_call_id
            .as_deref()
            .is_some_and(|call_id| worker_failed(payload, call_id))
        {
            return self.gate_nudge(
                payload,
                WORKER_FAILURE_GATE_MESSAGE,
                GATE_CUSTOM_TYPE,
                UNVERIFIED_MESSAGE,
            );
        }
        let generation = self.worker_generation.load(Ordering::SeqCst);
        if self
            .review_passed_generation
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .as_ref()
            == Some(&generation)
        {
            self.set_phase(Phase::Verified);
            return None;
        }
        let reviewer_call_id = self
            .last_reviewer_call_id
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone();
        if reviewer_call_id
            .as_deref()
            .is_some_and(|call_id| reviewer_passed(payload, call_id))
        {
            self.set_phase(Phase::Verified);
            *self
                .review_passed_generation
                .write()
                .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(generation);
            if let Some(call_id) = reviewer_call_id {
                self.journal_append(
                    JournalEvent::Review {
                        call: call_id,
                        pass: true,
                    },
                    false,
                );
            }
            self.journal_append(
                JournalEvent::Phase {
                    phase: Phase::Verified.label().to_owned(),
                },
                false,
            );
            self.journal_snapshot(false);
            self.emit_delivery_report(payload, delivery_report::Verdict::Verified, None);
            return None;
        }
        self.gate_nudge(payload, GATE_MESSAGE, GATE_CUSTOM_TYPE, UNVERIFIED_MESSAGE)
    }

    /// Execution-contract verification gate for Normal runs carrying an
    /// approved plan. A contract without a verification clause keeps the
    /// previous "visible but ungated" behavior. A contract is one-shot: the
    /// first matching successful command retires it.
    pub(crate) fn contract_gate_continuation(&self, payload: &Value) -> Option<Value> {
        let contract = self.active_contract()?;
        let verification = contract.verification.as_ref()?;
        if verification.commands().is_empty() {
            return None;
        }
        let approval_id = contract
            .approval_id
            .clone()
            .unwrap_or_else(|| "plan".to_owned());
        // A `--check` floor carries an empty plan: name the declared check
        // rather than an approval that never happened.
        let (gate_message, unverified_message) = contract_gate_messages(&contract);
        // Always state the commands. Matching is verbatim, so a model that has
        // to recall the exact text from the prompt it read several turns ago
        // guesses — and a guessed rewrite never satisfies the gate.
        let commands = verification.display();
        let gate_message = format!("{gate_message}\n\nCommands that satisfy it:\n{commands}");
        let gate_message = gate_message.as_str();
        // Without a durable boundary we cannot tell investigation-time
        // evidence from execution-time evidence. Fail closed: never accept a
        // command whose provenance we cannot prove.
        let Some(baseline) = contract.evidence_baseline.as_deref() else {
            return self.gate_nudge(
                payload,
                gate_message,
                VERIFICATION_GATE_CUSTOM_TYPE,
                unverified_message,
            );
        };
        // Whether the gate has already asked for evidence. A nudge means a
        // previous settle saw the contract unsatisfied, i.e. the check did
        // NOT pass the first time it was tried. That is the only failure
        // signal that survives: each settle gets its own projection, so the
        // earlier failed RESULT is gone by the time it passes.
        let failed_earlier = self.gate_nudges.load(Ordering::SeqCst) > 0;
        if let Some(call_id) =
            verification_evidence_passed(payload, verification.commands(), baseline)
        {
            // The gate is satisfied, but HOW it became satisfied matters: a
            // check that already failed once and only passed after the model
            // wrote files is either a real fix or a manufactured input. The
            // gate cannot tell them apart (it is domain-neutral by design), so
            // it reports the shape and leaves the judgement to the human.
            if let Some(note) = workspace_writes_after_failure(
                payload,
                verification.commands(),
                &call_id,
                failed_earlier,
            )
            .then(manufactured_note)
            .flatten()
            {
                // Journal first: the note must survive a headless run, and
                // `notify_level` returns early without a UI (print has none).
                self.journal_append(
                    JournalEvent::Verification {
                        approval_id: approval_id.clone(),
                        pass: true,
                        call: Some(format!(
                            "{call_id} (with workspace writes after a failed run)"
                        )),
                    },
                    true,
                );
                self.notify_level(NotifyLevel::Warning, &note);
                self.publish_verification_note(&note);
            }
            self.set_phase(Phase::Verified);
            self.journal_append(
                JournalEvent::Verification {
                    approval_id: approval_id.clone(),
                    pass: true,
                    call: Some(call_id.clone()),
                },
                false,
            );
            self.journal_append(
                JournalEvent::Phase {
                    phase: Phase::Verified.label().to_owned(),
                },
                false,
            );
            // The verification gate and the plan checklist are two different
            // records: the gate proves the command ran, `plan_step` says what
            // work finished. A verified plan whose own steps are still open is
            // a real completion-quality problem, not a cosmetic one — say so
            // before retiring the contract, and leave the evidence in the
            // journal so a headless host sees it too.
            if let Some(approval_id) = contract.approval_id.as_deref() {
                if let Some(plan) = self
                    .plan_file_path()
                    .and_then(|path| pir_builtin_mode::PlanFile::read(&path).ok().flatten())
                {
                    let (done, total) = plan.progress();
                    if total > 0 && done < total {
                        let note = format!(
                            "VERIFICATION PASSED with {done}/{total} plan steps still open. \
                             Run the remaining steps, or mark them done with `plan_step`, \
                             before treating the plan as complete."
                        );
                        self.journal_append(
                            JournalEvent::Verification {
                                approval_id: approval_id.to_owned(),
                                pass: true,
                                call: Some(format!("{call_id} (checklist {done}/{total})")),
                            },
                            true,
                        );
                        self.notify_level(NotifyLevel::Warning, &note);
                        self.publish_verification_note(&note);
                    }
                }
            }
            self.complete_contract(&approval_id, Some(call_id));
            return None;
        }
        self.gate_nudge(
            payload,
            gate_message,
            VERIFICATION_GATE_CUSTOM_TYPE,
            unverified_message,
        )
    }
}
