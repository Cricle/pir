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
            if record.kind == ApprovalKind::Plan {
                self.write_plan_decision(&record.id, "expired");
            }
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
            judge_agent: self
                .active_definition()
                .and_then(|definition| definition.evidence.map(|spec| spec.judge_agent.to_owned())),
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
        let Some(path) = super::session_file_of(session) else {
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
        // A replayed judge keeps classifying replayed delegations the way the
        // process that wrote them did, even when the mode's plugin is absent
        // in this build (that case is coerced to the baseline just below).
        *self
            .restored_judge_agent
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = state.judge_agent;
        self.judge_pass_replayed.store(
            state.review_passed_generation == Some(state.generation) && state.generation > 0,
            Ordering::SeqCst,
        );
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
        *self
            .restored_judge_agent
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = None;
        self.judge_pass_replayed.store(false, Ordering::SeqCst);
        *self
            .evidence
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = None;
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
            .evidence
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
    /// (invalidating any earlier PASS); judge calls remember their call id.
    ///
    /// `judge_agent` is the active mode's evidence judge (`"reviewer"` for the
    /// built-in modes); every other agent counts as a worker.
    pub(crate) fn record_subagent_agents(
        &self,
        call_id: Option<&str>,
        agents: &[String],
        judge_agent: &str,
    ) {
        let has_worker = pir_builtin_mode::has_worker_other_than(agents, judge_agent);
        let has_reviewer = pir_builtin_mode::has_named_agent(agents, judge_agent);
        // A live delegation supersedes whatever a resumed journal replayed.
        self.judge_pass_replayed.store(false, Ordering::SeqCst);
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
            // A submission describes the generation it verified; new worker
            // output makes it describe the wrong code.
            *self
                .evidence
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
            // The earlier submission described a verdict this new judge call
            // is about to replace; it must not be quoted as the reason or the
            // report line for whatever the new judge decides.
            *self
                .evidence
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

    /// The evidence judge agent for the active mode (`"reviewer"` when the
    /// mode declares no evidence spec of its own, or when only a restored
    /// journal names one).
    pub(crate) fn judge_agent(&self) -> String {
        if let Some(spec) = self
            .active_definition()
            .and_then(|definition| definition.evidence)
        {
            return spec.judge_agent.to_owned();
        }
        self.restored_judge_agent
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
            .unwrap_or_else(|| "reviewer".to_owned())
    }

    /// The newest `submit_evidence` submission, if any.
    pub(crate) fn evidence_snapshot(&self) -> Option<EvidenceRecord> {
        self.evidence
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
    }

    /// Record one `submit_evidence` submission.
    ///
    /// A `pass` marks the current worker generation as review-passed — the
    /// exact field the legacy reviewer-text path set — so generation
    /// invalidation and journal recovery work unchanged. A `fail` supersedes
    /// an earlier pass: an agent cannot pass, fail, and still settle.
    pub(crate) fn record_evidence(&self, pass: bool, summary: &str, checks: Vec<EvidenceCheck>) {
        self.judge_pass_replayed.store(false, Ordering::SeqCst);
        let generation = self.worker_generation.load(Ordering::SeqCst);
        *self
            .evidence
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(EvidenceRecord {
            pass,
            summary: summary.trim().to_owned(),
            checks,
        });
        *self
            .review_passed_generation
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = pass.then_some(generation);
        // Journal the submission so a resume replays it as the authoritative
        // verdict for this generation (the same shape the text path wrote).
        self.journal_append(
            JournalEvent::Review {
                call: self
                    .last_reviewer_call_id
                    .read()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .clone()
                    .unwrap_or_default(),
                pass,
            },
            false,
        );
    }

    /// Ask for one more turn when a settled run has not met its completion
    /// contract. Three gates share the same 3-nudge budget:
    ///   - Evidence modes: a worker exists but no accepted `submit_evidence`
    ///     submission backs the current generation.
    ///   - Legacy gated modes (`wants_settle_handler` without an evidence
    ///     spec): the reviewer's own PASS text is the verdict.
    ///   - Plan contract: an approved plan with verification criteria but no
    ///     successful verification tool result.
    ///
    /// A plain Normal run with no contract is never gated.
    pub(crate) fn gate_continuation(&self, payload: &Value) -> Option<Value> {
        let mode = self.mode();
        let definition = self.definition(mode.label());
        if let Some(spec) = definition
            .as_ref()
            .and_then(|definition| definition.evidence)
        {
            return self.evidence_gate_continuation(payload, Some(spec));
        }
        if definition
            .as_ref()
            .is_some_and(|definition| definition.wants_settle_handler)
        {
            return self.evidence_gate_continuation(payload, None);
        }
        if mode.is_normal() {
            return self.contract_gate_continuation(payload);
        }
        None
    }

    /// The reviewer/evidence gate: a worker was delegated and the run may only
    /// settle once independent evidence accepts it.
    ///
    /// `Some(spec)` is the tool-submission contract: an accepted `pass`
    /// submission for this worker generation plus a successful call from
    /// `spec.judge_agent`. `None` is the legacy text contract: the reviewer's
    /// own PASS text is the verdict. Both paths share the worker-failure fence,
    /// the nudge budget and the Verified block.
    pub(crate) fn evidence_gate_continuation(
        &self,
        payload: &Value,
        spec: Option<crate::plugins::mode_registry::EvidenceSpec>,
    ) -> Option<Value> {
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
        // The built-in texts say FOREMAN and reviewer; a mode with its own
        // judge gets the same messages in its own terms.
        let judge = spec.map(|spec| spec.judge_agent).unwrap_or("reviewer");
        let worker_failure_message = worker_failure_message_for(judge);
        let unverified_message = unverified_message_for(judge);
        if worker_call_id
            .as_deref()
            .is_some_and(|call_id| worker_failed(payload, call_id))
        {
            return self.gate_nudge(
                payload,
                &worker_failure_message,
                GATE_CUSTOM_TYPE,
                &unverified_message,
            );
        }
        let generation = self.worker_generation.load(Ordering::SeqCst);
        let review_passed = *self
            .review_passed_generation
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            == Some(generation);
        let reviewer_call_id = self
            .last_reviewer_call_id
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone();
        match spec {
            Some(spec) => {
                // The submission is the verdict; the judge's successful call
                // is the proof it was actually adjudicated. Neither half is
                // parsed from text.
                //
                // When the judge's call has a result in this payload, that
                // result decides: a failed, errored or judge-less row keeps
                // the gate shut no matter what was submitted.
                //
                // A resumed session is the one case with no result to read:
                // the journal replays the verdict but the settle payload
                // carries no row for the judge call that justified it. Only a
                // verdict the journal itself replayed (`judge_pass_replayed`,
                // cleared by any live delegation or submission) may stand on
                // its own; everything else without a judge row stays gated.
                let judge_ok = reviewer_call_id.as_deref().is_some_and(|call_id| {
                    match subagent_result(payload, call_id) {
                        // Two independent facts: the judge call completed
                        // without an error, and the judge's own verdict was
                        // PASS. A successful call that answered FAIL is proof
                        // the work did NOT pass — treating it as "adjudicated"
                        // let a model submit `pass` over a FAIL review and
                        // settle Verified.
                        Some(_) => {
                            judge_succeeded(payload, call_id, spec.judge_agent)
                                && judge_agent_passed(payload, call_id, spec.judge_agent)
                        }
                        None => self.judge_pass_replayed.load(Ordering::SeqCst),
                    }
                });
                if review_passed && judge_ok {
                    // The judge accepted the work and the model submitted a
                    // pass. What is left is the submission's own citations:
                    // a `pass` that rests on a tool call which is missing,
                    // errored, still running, or older than the last change to
                    // the workspace is not evidence, so the run stays gated.
                    let rejected = self.grade_submission(payload, spec.judge_agent);
                    if let Some(reason) = rejected {
                        return self.gate_nudge(
                            payload,
                            &reason,
                            GATE_CUSTOM_TYPE,
                            &unverified_message,
                        );
                    }
                    return self.mark_verified(payload, reviewer_call_id);
                }
            }
            None => {
                if review_passed {
                    self.set_phase(Phase::Verified);
                    return None;
                }
                if reviewer_call_id
                    .as_deref()
                    .is_some_and(|call_id| reviewer_passed(payload, call_id))
                {
                    *self
                        .review_passed_generation
                        .write()
                        .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(generation);
                    return self.mark_verified(payload, reviewer_call_id);
                }
            }
        }
        let gate_message = match spec {
            Some(spec) => gate_message_for(spec.judge_agent, spec.tool),
            None => GATE_MESSAGE.to_owned(),
        };
        self.gate_nudge(
            payload,
            &gate_message,
            GATE_CUSTOM_TYPE,
            &unverified_message,
        )
    }

    /// Grade the current submission's cited checks against the transcript.
    ///
    /// Returns the gate message to send when a `pass` rests on a check that
    /// does not hold, or `None` when the submission may stand. The verdicts
    /// are written back onto the record so the delivery report and the
    /// unverified reason can name the failing rows.
    fn grade_submission(&self, payload: &Value, judge_agent: &str) -> Option<String> {
        let mut record = self.evidence_snapshot()?;
        let before: Vec<Option<Result<(), String>>> = record
            .checks
            .iter()
            .map(|check| check.verdict.clone())
            .collect();
        grade_evidence_checks(payload, &mut record.checks, judge_agent);
        let graded = before
            != record
                .checks
                .iter()
                .map(|check| check.verdict.clone())
                .collect::<Vec<_>>();
        if graded {
            *self
                .evidence
                .write()
                .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(record.clone());
        }
        // Only a `pass` is held to its citations: a `fail` is the honest
        // answer and needs no proof.
        if !record.pass {
            return None;
        }
        // A pass with no evidence rows is a claim with nothing behind it. The
        // tool contract says a pass must cite at least one tool call per
        // claim, so refuse the shape here as well (a model can reach this
        // gate only through the tool, but the journal replay can restore an
        // older submission).
        if record.checks.is_empty() {
            return Some(
                "EVIDENCE GATE: a `pass` must include at least one `checks` row, and every row \
                 must cite the tool-call ids whose results prove its claim. Re-run the work, \
                 then submit again with those ids."
                    .to_owned(),
            );
        }
        let failing: Vec<String> = record
            .checks
            .iter()
            .filter_map(|check| {
                check
                    .failure()
                    .map(|reason| format!("{} ({reason})", check.claim))
            })
            .collect();
        if failing.is_empty() {
            return None;
        }
        Some(format!(
            "EVIDENCE GATE: the submitted verdict cites evidence that does not hold. Re-run the \
             work so each claim rests on a tool call that finished successfully after the last \
             change to the workspace, then submit again with those tool-call ids:\n- {}",
            failing.join("\n- ")
        ))
    }

    /// Enter Verified and publish the existing records (journal, snapshot,
    /// delivery report). `set_phase` de-duplicates a repeated phase write.
    fn mark_verified(&self, payload: &Value, reviewer_call_id: Option<String>) -> Option<Value> {
        self.set_phase(Phase::Verified);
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
        None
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
        if let Some(call_id) = verification_evidence_passed(
            payload,
            verification.commands(),
            baseline,
            &self.judge_agent(),
        ) {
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

/// Whether the judge agent's latest `subagent` call completed and produced a
/// non-failed result row for that agent.
///
/// This is the structural half of the evidence contract: a `pass` submission
/// is only credible when the named judge actually ran. The check reuses the
/// payload normalization (`subagent_result`) and the per-row failure rules
/// (`result_row_failed`) the worker fence already trusts; no reviewer text is
/// parsed.
fn judge_succeeded(payload: &Value, call_id: &str, judge_agent: &str) -> bool {
    let Some(result) = subagent_result(payload, call_id) else {
        return false;
    };
    if result.is_error {
        return false;
    }
    if result
        .status
        .is_some_and(|status| !status.eq_ignore_ascii_case("ok"))
    {
        return false;
    }
    let Some(results) = result.results else {
        return false;
    };
    results
        .iter()
        .rev()
        .find(|row| row.get("agent").and_then(Value::as_str) == Some(judge_agent))
        .is_some_and(|row| !result_row_failed(row))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn cited_payload() -> Value {
        serde_json::json!({
            "context": {
                "llmMessages": [
                    {
                        "role": "assistant",
                        "content": [
                            {"type": "toolCall", "id": "call_1", "name": "read", "arguments": {}}
                        ]
                    },
                    {
                        "role": "toolResult",
                        "toolCallId": "call_1",
                        "toolName": "read",
                        "content": [{"type": "text", "text": "hello"}],
                        "isError": false
                    }
                ]
            }
        })
    }

    fn judge_payload(first_line: &str) -> Value {
        serde_json::json!({
            "context": {
                "llmMessages": [
                    {
                        "role": "toolResult",
                        "toolCallId": "call_r",
                        "toolName": "subagent",
                        "content": [{"type": "text", "text": first_line}],
                        "isError": false
                    }
                ]
            }
        })
    }

    /// V5-002: the tool contract says a `pass` must cite tool calls. A
    /// submission with no rows is rejected with an accurate reason instead of
    /// being graded (and burned as a nudge) later.
    #[test]
    fn a_pass_without_citations_is_rejected() {
        let state = ModeState::new();
        state.record_evidence(true, "looks done", Vec::new());
        let reason = state
            .grade_submission(
                &serde_json::json!({"context": {"llmMessages": []}}),
                "reviewer",
            )
            .expect("an uncited pass must be rejected");
        assert!(reason.contains("checks"), "{reason}");
    }

    /// The conforming shape is accepted: one row, one finished cited call.
    #[test]
    fn a_pass_citing_a_finished_call_is_accepted() {
        let state = ModeState::new();
        state.record_evidence(
            true,
            "read back the file",
            vec![EvidenceCheck {
                claim: "the file exists".to_owned(),
                tool_call_ids: vec!["call_1".to_owned()],
                verdict: None,
            }],
        );
        assert_eq!(state.grade_submission(&cited_payload(), "reviewer"), None);
    }

    /// F5 P1: the judge's own verdict is consulted. A successful reviewer call
    /// whose text is FAIL is not evidence the work passed, and must not be
    /// accepted behind a model-submitted `pass`.
    #[test]
    fn a_fail_judge_is_not_a_verdict() {
        let failing = judge_payload("FAIL\nmissing answer.txt");
        assert!(!judge_agent_passed(&failing, "call_r", "reviewer"));
        let passing = judge_payload("PASS\nread back hello");
        assert!(judge_agent_passed(&passing, "call_r", "reviewer"));
    }
}
