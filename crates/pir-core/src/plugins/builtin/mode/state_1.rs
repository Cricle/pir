use super::*;

impl ModeState {
    /// The active contract only when it came from an approved plan.
    ///
    /// `--check` also arms an `ExecutionContract`, but with an empty plan and
    /// no steps. Plan surfaces (`plan_step`, the plan band, the plan panel
    /// section) must not appear for a plain declared-check run.
    pub(crate) fn plan_contract(&self) -> Option<ExecutionContract> {
        self.active_contract()
            .filter(|contract| !contract.plan.trim().is_empty())
    }

    /// Whether `plan_step` may run: the plan is executing under a contract, OR
    /// its verification just retired the contract and its checklist can still
    /// be finished.
    ///
    /// The second half matters because a model often runs the acceptance
    /// command before writing the last `plan_step` call. Without it the final
    /// tick answered `Tool plan_step not found` and the plan stayed `1/2`
    /// forever — exactly what a real ConPTY run showed. Only the plan whose own
    /// approval id matches the durable `verification_passed_id` qualifies; a
    /// new plan, or a completed one replaced by another, does not.
    pub(crate) fn completed_plan_allows_steps(&self) -> bool {
        if self.active_contract().is_some() {
            return false;
        }
        let Some(id) = self.verification_passed_id() else {
            return false;
        };
        self.plan_file_path()
            .and_then(|path| pir_builtin_mode::PlanFile::read(&path).ok().flatten())
            .is_some_and(|plan| plan.approval.as_deref() == Some(id.as_str()))
    }

    /// `plan_step` is a plan surface: armed while the contract runs, and while
    /// a just-completed plan still has steps to tick.
    pub(crate) fn plan_step_armed(&self) -> bool {
        self.plan_contract().is_some() || self.completed_plan_allows_steps()
    }

    pub(crate) fn declared_checks(&self) -> Vec<String> {
        self.declared_checks
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
    }

    /// Where the declared checks came from.
    ///
    /// Read at lane selection to record the guarantee in the ledger; the
    /// checks themselves are the same either way.
    pub(crate) fn check_source(&self) -> CheckSource {
        *self
            .check_source
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    pub(crate) fn set_check_source(&self, source: CheckSource) {
        *self
            .check_source
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = source;
    }

    /// Replace the session's declared checks. Empty clears the floor.
    pub(crate) fn set_declared_checks(&self, checks: Vec<String>) {
        *self
            .declared_checks
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = checks;
    }

    pub(crate) fn chosen_lane(&self) -> Option<LaneChoice> {
        self.chosen_lane
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
    }

    /// The tools this session's lane advertises, when the lane narrows at all.
    ///
    /// `None` when no lane was chosen, or when the lane keeps the host's
    /// declaration (foreman restricts itself through `MODE_ALLOWED_TOOLS`).
    ///
    /// Names the lane's list does not mention stay advertised when they are not
    /// standard tools: an extension's or a user's own tool is not the lane's to
    /// hide, and hiding one would be the "crippled by default" failure the plan
    /// rules out. Only names whose absence is a decision get hidden.
    pub(crate) fn lane_declared_set(&self) -> Option<std::collections::BTreeSet<String>> {
        let size = self.chosen_lane()?.size;
        let declared_set = pir_builtin_mode::lane_tool_set(size)?;
        let context = self.context()?;
        if !context.is_active() {
            return None;
        }
        let session = context.session()?;
        let registered: std::collections::BTreeSet<String> = session
            .all_tools()
            .iter()
            .map(|tool| tool.name.clone())
            .collect();
        let mut allowed: std::collections::BTreeSet<String> = declared_set
            .iter()
            .filter(|name| registered.contains(**name))
            .map(|name| (*name).to_string())
            .collect();
        for name in registered {
            if !is_standard_tool(&name) {
                allowed.insert(name);
            }
        }
        Some(allowed)
    }

    /// Retire the chosen lane after the user deliberately left it, and record that
    /// the choice was theirs.
    ///
    /// Two independent facts live in this file, which is why it is rewritten
    /// rather than deleted:
    ///
    /// - `lane` says what the sizer chose, so a resume keeps the guarantee the
    ///   task was routed for instead of re-sizing a fresh prompt;
    /// - `userChose` says the human overrode the sizer, so a resume does not
    ///   walk straight back into the lane they left.
    ///
    /// Clearing `lane` alone would lose the second, and the override would last
    /// exactly one process.
    pub(crate) fn leave_chosen_lane(&self) {
        *self
            .chosen_lane
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = None;
        self.note_user_chose_mode();
        let Some(context) = self.context() else {
            return;
        };
        persist_lane_record(
            &context,
            &serde_json::json!({
                "version": 1,
                "lane": Value::Null,
                "mode": self.mode().label(),
                "userChose": true,
            }),
        );
    }

    /// Forget both the chosen lane and the user's override.
    ///
    /// The record is deleted rather than rewritten: `/mode auto` is an explicit
    /// request to forget, and keeping a "userChose" flag would keep blocking the
    /// sizer it was asked to hand back to.
    pub(crate) fn clear_lane_choice(&self) {
        *self
            .chosen_lane
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = None;
        self.clear_user_chose_mode();
        let Some(context) = self.context() else {
            return;
        };
        let path = context
            .session()
            .and_then(super::session_file_of)
            .map(|path| path_for_suffix(path.as_ref(), LANE_SIDECAR_SUFFIX));
        let Some(path) = path else {
            return;
        };
        match std::fs::remove_file(&path) {
            Ok(()) => {}
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => {
                crate::ext_diag!("[mode] failed to clear lane at {}: {error}", path.display());
            }
        }
    }

    /// Mark that the user typed `/mode …`, which permanently disables auto
    /// selection for this session.
    pub(crate) fn note_user_chose_mode(&self) {
        self.user_chose_mode.store(true, Ordering::SeqCst);
    }

    pub(crate) fn user_chose_mode(&self) -> bool {
        self.user_chose_mode.load(Ordering::SeqCst)
    }

    pub(crate) fn clear_user_chose_mode(&self) {
        self.user_chose_mode.store(false, Ordering::SeqCst);
    }

    /// Why a large task cannot take the foreman lane on this host.
    ///
    /// Both answers are properties of the host, not of the task, so they demote
    /// the lane instead of refusing to run: the declared-check floor still
    /// gates the work, it is just a weaker guarantee than an independent
    /// reviewer.
    pub(crate) fn foreman_unavailable(
        &self,
        context: &PluginContext,
    ) -> Option<ForemanUnavailable> {
        if self.settings().approvals != ApprovalMode::Auto {
            // Manual approvals queue every worker for a human. `pir -p` has
            // nobody to decide, so the run would park on the first worker and
            // the task would never finish — the exact failure D3 must not
            // introduce.
            return Some(ForemanUnavailable::ManualApprovals);
        }
        // The one-shot `pir print` host has no terminal and no user: nobody
        // can answer the reviewer gate, and nothing renders `/subagents`.
        // Measured on a real task against this host, a large prompt that
        // routed here either produced a dead end (when the tool selection had
        // no `subagent`) or ran past the caller's wall clock while delegating
        // (`RESULTS.md` records the same 96-turn nested cost for foreman).
        //
        // The test is the host MODE, not `has_ui`: a session-service fixture or
        // an SDK host may also have no UI while still being driven by some
        // caller that can act on a worker transcript, and demoting every such
        // host would silently change those guarantees. `Print` is the exact
        // one-shot invocation that has no follow-up at all. The declared-check
        // floor still gates a print run, so this costs a weaker guarantee, not
        // no guarantee.
        if context.session().is_some_and(|session| {
            matches!(
                session.mode(),
                crate::plugins::services::ExtensionMode::Print
            )
        }) {
            return Some(ForemanUnavailable::HeadlessHost);
        }
        let active = context
            .session()
            .map(|session| session.active_tools())
            .unwrap_or_default();
        // An empty snapshot means the host does not expose active tools; do
        // not demote a lane the host may support (same convention as
        // `switch_mode`).
        if !active.is_empty() && !active.iter().any(|name| name.as_ref() == "subagent") {
            return Some(ForemanUnavailable::NoSubagentTool);
        }
        // A delegated child session is an in-process EPHEMERAL session
        // (`AgentSessionConfig::session = None`, see `plugins::subagent::child`),
        // so it has no transcript file and no sidecars. The foreman journal,
        // the evidence ledger and the lane record are all suffixes of that
        // file, so the lane has nowhere to live here. This is also the belt to
        // `maybe_choose_lane`'s guard: even a future caller that asks about a
        // child gets a refusal instead of a foreman lane inside a worker.
        if session_file(context).is_none() {
            return Some(ForemanUnavailable::HeadlessHost);
        }
        None
    }

    /// Start a fresh gate attempt at a user-prompt boundary.
    ///
    /// `gate_nudges` is a per-**attempt** budget, but nothing reset it at the
    /// boundary that defines an attempt. A task that exhausted the budget and
    /// ended UNVERIFIED therefore left it spent for the rest of the session:
    /// the next task's settle asked for no continuation, so D1's floor stopped
    /// verifying anything after the first failure. That is the one thing the
    /// floor must not do — a session runs many tasks, and each starts with its
    /// own rework budget.
    ///
    /// Only a `messageType: "user"` run is a new attempt. A custom-message run
    /// continues the run that already owns the budget, and a settle
    /// continuation never re-enters `before_agent_start` at all, so resetting
    /// here cannot turn the gate into a loop.
    ///
    /// **Call order matters:** this must run *after*
    /// [`Self::settle_unverified_attempt`], which keys off `Phase::Unverified`.
    /// Clearing the phase first would lose the failure D2b counts.
    pub(crate) fn begin_attempt(&self) {
        self.gate_nudges.store(0, Ordering::SeqCst);
        // Clear a verdict left over from the previous task so the footer does
        // not claim the new task is already verified (or already failed).
        // A mode whose phase describes something other than an attempt (plan
        // mode's describes the plan) opts out by not resetting it here.
        if !self
            .active_definition()
            .is_some_and(|definition| definition.accepts_plans)
            && matches!(
                self.phase(),
                Phase::Verified | Phase::Unverified | Phase::Rework
            )
        {
            self.set_phase(Phase::Idle);
        }
    }

    /// Settle a task that ended UNVERIFIED into the D2b sidecar, once, and return
    /// this session's failure count.
    ///
    /// The gate marks `Phase::Unverified` when its nudge budget runs out, but
    /// it has no `PluginContext` there, so the count is written at the next
    /// prompt boundary instead. `unverified_counted` makes this idempotent: a
    /// session can cross many `before_agent_start` boundaries while still
    /// Unverified, and each is the same one failed task.
    ///
    /// Returns the count **after** settling so the caller decides escalation on
    /// the same number the next sizing will read, rather than re-reading the
    /// sidecar and risking a different answer.
    pub(crate) fn settle_unverified_attempt(&self, context: &PluginContext) -> u32 {
        if self.phase() == Phase::Unverified
            && !self.unverified_counted.swap(true, Ordering::SeqCst)
        {
            let failed = record_failed_attempt(context);
            crate::ext_diag!(
                "[mode] task ended unverified; this session now has {failed} failed task(s), \
                 which sizes the next one up a lane"
            );
            return failed;
        }
        persisted_failed_attempts(context)
    }

    /// Escalate a lane that has now failed twice, before sizing can re-pick it.
    ///
    /// **Why this cannot be `size_task`'s `failed_attempts` rule alone.** D2b
    /// feeds that rule, but D3 fixes the lane once per session
    /// (`chosen_lane().is_some()` short-circuits), so within one session the
    /// count could never change the lane — the exact case where a task keeps
    /// failing. Escalation therefore has to *replace* the chosen lane, which is
    /// why it lives here and not in the sizer.
    ///
    /// **Only one rung exists to climb.** The plan's `attempt 2 fails → one lane
    /// up` names `verified-normal → foreman`, and that is the only step that
    /// raises a *guarantee*: Medium's floor needs checks a planned phase wrote,
    /// and nothing produces one in a headless run, so calling Small → Medium an
    /// escalation would claim a guarantee the lane does not have. With no fourth
    /// guarantee above the reviewer, foreman is the top rung and a task already
    /// there keeps its lane.
    ///
    /// De-escalation never happens here: a session that stops failing keeps the
    /// lane it escalated to, because dropping back automatically would let one
    /// lucky pass silently weaken every later task.
    ///
    /// Returns `true` when the lane was raised to foreman. The caller needs no
    /// text back: the notice and the `MODE CHANGED` transition are delivered
    /// here.
    pub(crate) fn escalate_after_failure(&self, context: &PluginContext, failed: u32) -> bool {
        // Two attempts at the same task: the first rework pass is the gate's,
        // the second means the lane itself is not enough.
        const ATTEMPTS_BEFORE_ESCALATION: u32 = 2;
        if failed < ATTEMPTS_BEFORE_ESCALATION {
            return false;
        }
        let Some(choice) = self.chosen_lane() else {
            return false;
        };
        // The strongest lane any installed mode declares, not a named one: a
        // host without the mode that owns the gate has nowhere higher to go.
        // Compare *guarantees*, not identities — a small task's lane is normal,
        // which declares no guarantee at all, and testing `is_none` would read
        // that as "already the strongest" and never escalate.
        let Some(target) = self.strongest_mode() else {
            return false;
        };
        if choice.size == size::TaskSize::Large
            || self.lane_guarantee(&choice.mode) >= self.lane_guarantee(&target)
        {
            return false;
        }
        // A human typed `/mode …` for this session. Their instruction outranks
        // the escalation the same way it outranks the sizer.
        if self.user_chose_mode() {
            return false;
        }
        // The same host limits the sizer obeys: escalating into a lane that
        // cannot delegate would park the task on a decision nobody makes.
        if let Some(why) = self.foreman_unavailable(context) {
            let notice = format!(
                "Task lane: escalation to foreman refused after {failed} failed task(s) — {}.",
                why.reason()
            );
            self.notify(&notice);
            return false;
        }

        let escalated = LaneChoice {
            size: size::TaskSize::Large,
            mode: target,
            reason: "escalated after two failed attempts in this session",
            // A foreman lane verifies through its reviewer, not through D1's
            // declared-check floor, so there is no check source to record.
            check_source: CheckSource::None,
        };
        let notice = lane_summary(&escalated, None);
        // Same order as `maybe_choose_lane`: apply the guarantee, then record
        // it, so a crash between the two re-sizes on the next prompt instead of
        // leaving a lane claiming a guarantee the mode is not enforcing.
        let escalated_mode = escalated.mode.clone();
        apply_mode_with_notice(self, escalated_mode.clone(), Some(&notice));
        self.set_pending_transition(format!(
            "MODE CHANGED to {} by lane escalation after {failed} failed tasks. This supersedes \
             every earlier mode instruction in this conversation.\n{notice}",
            escalated_mode.label()
        ));
        *self
            .chosen_lane
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(escalated.clone());
        self.persist_lane(context, &escalated);
        true
    }

    /// Derive the sizing inputs from the `before_agent_start` payload, pick a
    /// lane once per session, and route the mode when the lane asks for it.
    ///
    /// Selection happens at the first user prompt only: a lane is a property of
    /// the *task*, not of every turn, so re-deriving it per prompt would let a
    /// long conversation flip guarantees mid-flight.
    ///
    /// Only two inputs are available at this seam without touching the session
    /// store: the prompt text (which carries the `@file` references and the
    /// step structure) and the workspace's module count. That is enough — the
    /// third signal is the attempt ledger, which is D2b.
    pub(crate) fn maybe_choose_lane(
        &self,
        event: &PluginEvent<'_>,
        context: &PluginContext,
    ) -> Option<LaneChoice> {
        // A delegated child session must never size or route itself.
        //
        // Worker and reviewer children run as in-process EPHEMERAL sessions
        // (`AgentSessionConfig::session = None`, see `plugins::subagent::child`):
        // no transcript file, no sidecars, no user. Lane selection is a
        // property of the TOP-LEVEL user task; sizing a worker brief again
        // classifies it Large and escalates the CHILD into foreman, whose
        // prompt then asks IT to delegate — recursion that multiplies the run's
        // cost and hides the worker's writes behind nested transcripts
        // (acc2 F2/F8). `foreman_unavailable` refuses the same hosts, so the
        // lane stays unreachable even if a future caller asks directly.
        if session_file(context).is_none() {
            return None;
        }
        if self.user_chose_mode() || self.chosen_lane().is_some() {
            return None;
        }
        // Auto-selection only ever escalates a *plain* run. If the session is
        // already in foreman or plan, something else decided it.
        if !self.mode().is_normal() {
            return None;
        }
        let prompt = event
            .payload
            .get("prompt")
            .and_then(Value::as_str)
            .unwrap_or_default();
        if prompt.trim().is_empty() {
            return None;
        }

        let named_files = prompt
            .split_whitespace()
            .filter_map(|word| word.strip_prefix('@'))
            .filter(|name| !name.is_empty())
            .map(str::to_owned)
            .collect::<Vec<_>>();
        let inputs = size::TaskInputs {
            named_files,
            touched_modules: 0,
            prompt_shape: size::PromptShape::from_prompt(prompt),
            // D2b: a session that already lost a task to the gate sizes the
            // next one up. `size_task` treats a retry as Large, which is the
            // whole point — a task that defeated one verified attempt should
            // not be routed into the same lane a second time.
            failed_attempts: Some(persisted_failed_attempts(context)),
        };
        let size = size::size_task(&inputs);
        let demoted = if size == size::TaskSize::Large {
            self.foreman_unavailable(context)
        } else {
            None
        };
        let choice = LaneChoice {
            size,
            // The strongest lane this host defines is the escalation target;
            // the baseline when the task is smaller or the host cannot sustain
            // it.
            mode: match (size, demoted) {
                (size::TaskSize::Large, None) => {
                    self.strongest_mode().unwrap_or_else(ModeId::normal)
                }
                _ => ModeId::normal(),
            },
            reason: size.reason(),
            // The lane name is the task's *size*; this records the guarantee
            // separately. They are independent on purpose: a Medium task with
            // only a `--check` line is still Medium-sized, it just has Small's
            // weaker floor — and the ledger says exactly that instead of
            // renaming the task or overstating the floor.
            check_source: self.check_source(),
        };
        let notice = lane_summary(&choice, demoted);

        // Apply the guarantee first, then record it. A crash between the two
        // leaves a mode with no lane record, which re-sizes on the next prompt
        // and reproduces the same answer; the reverse order would leave a lane
        // claiming a guarantee the mode is not enforcing.
        if !choice.mode.is_normal() {
            // Foreman's prompt section is added later in this same dispatch,
            // but the transcript still holds the old mode's instructions: say
            // so, exactly as a user-typed `/mode` does.
            let target = choice.mode.clone();
            apply_mode_with_notice(self, target.clone(), Some(&notice));
            self.set_pending_transition(format!(
                "MODE CHANGED to {} by lane selection. This supersedes every earlier mode \
                 instruction in this conversation.\n{notice}",
                target.label()
            ));
        } else {
            // Small and Medium stay in the mode the session already had: no
            // guarantee changed, so the model needs no transcript note and the
            // prompt costs no extra byte. The user is told and the sidecar
            // records it.
            self.notify(&notice);
        }
        *self
            .chosen_lane
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(choice.clone());
        self.persist_lane(context, &choice);
        Some(choice)
    }

    /// Refuse a `/mode` that would lower the guarantee of a run in flight.
    ///
    /// Only the foreman lane has a guarantee to lose: dropping out of it
    /// mid-run abandons the independent reviewer that the task was routed for,
    /// which is the one thing the lane promised. With nothing in flight there
    /// is nothing to protect, and the user is always right — they may be done
    /// with the task and starting another.
    pub(crate) fn lane_switch_block_reason(&self, target: &ModeId) -> Option<String> {
        let choice = self.chosen_lane()?;
        // Leaving a lane that promises nothing loses nothing, and moving to one
        // that promises at least as much cannot lower it.
        if choice.mode.is_normal()
            || self
                .lane_guarantee(target)
                .zip(self.lane_guarantee(&choice.mode))
                .is_some_and(|(target, current)| target <= current)
        {
            return None;
        }
        if !self.run_in_flight() {
            return None;
        }
        Some(format!(
            "This task was routed to the {} lane ({}). Switching to {} mid-run would drop that \
             guarantee before the work is verified. Let the run finish, then switch — or start a \
             new session for a task that needs a different lane.",
            choice.label(),
            choice.reason,
            target.label()
        ))
    }

    /// Whether a run is in flight. Exposed separately from the switch refusal
    /// because `/mode auto` and a lane change guard on the same fact but are not
    /// leaving the lane themselves.
    pub(crate) fn run_in_flight(&self) -> bool {
        self.context()
            .and_then(|context| context.session().map(|session| !session.is_idle()))
            .unwrap_or(false)
    }

    /// Write the chosen lane beside the session, until B1's task record owns it.
    ///
    /// A third sidecar for the same reason `<session>.checks.json` is one: the
    /// mode sidecar is rewritten wholesale on every transition, so a field
    /// stored there would not survive the very switch this lane may cause.
    pub(crate) fn persist_lane(&self, context: &PluginContext, choice: &LaneChoice) {
        persist_lane_record(
            context,
            &serde_json::json!({
                "version": 1,
                "lane": choice.label(),
                "mode": choice.mode.label(),
                "reason": choice.reason,
                "checkSource": choice.check_source.as_str(),
                "userChose": false,
            }),
        );
    }

    /// Arm the declared-check verification floor for one task boundary.
    ///
    /// Called once per prompt, not once per session: `complete_contract`
    /// retires a satisfied contract, so a session that runs several prompts
    /// would otherwise lose its floor after the first success. The baseline is
    /// recomputed every time for the same reason — carrying it forward would
    /// let task 1's evidence satisfy task 2's check.
    ///
    /// Returns `true` when a contract was installed.
    pub(crate) fn arm_declared_check_floor(&self, context: &PluginContext) -> bool {
        if !self.mode().is_normal() {
            // Foreman and plan have their own gates; plan installs the real
            // contract on approval. Only plain Normal needs this floor.
            return false;
        }
        // An approved plan's contract is strictly stronger: it carries the
        // plan the model must follow. Never let a `--check` line replace it.
        if self
            .active_contract()
            .is_some_and(|contract| !contract.plan.trim().is_empty())
        {
            return false;
        }
        let checks = self.declared_checks();
        if checks.is_empty() {
            return false;
        }
        // `set_active_contract` clears the pass markers, so a fresh prompt
        // starts a fresh gate. Re-arming mid-run would reset a satisfied
        // contract, which is why this is called at the prompt boundary only.
        self.set_active_contract(ExecutionContract {
            // A declared-check floor has no plan. The prompt-injection arm
            // tolerates that (see the `verification`-only branch).
            plan: String::new(),
            verification: Some(journal::Verification(checks)),
            approval_id: None,
            evidence_baseline: shell_call_baseline(context),
            // A declared-check floor has no plan, so it has no steps either.
            tasks: Vec::new(),
        });
        true
    }

    /// Take `--check` from the process handoff, once.
    ///
    /// The CLI sets `PIR_CHECK` at startup (one process, one invocation),
    /// mirroring `PIR_PERF_PROFILE`. It is **consumed** here rather than read:
    /// a foreman worker is a child session in the same process, and it must
    /// not inherit the parent's check — a worker has its own job and gating it
    /// on the parent's command would stall it three nudges for nothing.
    ///
    /// Consumption goes through [`crate::check_handoff`], which remembers the
    /// value instead of calling the thread-unsafe `remove_var`; child
    /// PROCESSES clear the variable themselves.
    pub(crate) fn take_declared_checks_from_env() -> Vec<String> {
        let Some(raw) = crate::check_handoff::take_check_handoff() else {
            return Vec::new();
        };
        raw.split('\n')
            .map(str::trim)
            .filter(|line| !line.is_empty())
            .map(str::to_owned)
            .collect()
    }

    pub(crate) fn verification_passed_id(&self) -> Option<String> {
        self.verification_passed_id
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
    }

    pub(crate) fn verified_call(&self) -> Option<String> {
        self.verified_call
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
    }

    /// Retire a satisfied one-shot contract. The approval id and call id stay
    /// as audit markers; the plan stops being injected and gated immediately.
    pub(crate) fn complete_contract(&self, approval_id: &str, call: Option<String>) {
        *self
            .verification_passed_id
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(approval_id.to_owned());
        *self
            .verified_call
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = call.clone();
        *self
            .active_contract
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = None;
        self.gate_nudges.store(0, Ordering::SeqCst);
        // The contract is satisfied: move the phase out of any Rework/Unverified
        // state and republish it. Without this the status cell kept the last
        // gate phase, so a run that DID verify still read as UNVERIFIED to a
        // host that inspects the live cells (the print host's exit mapping).
        // `set_phase` calls `refresh_status`, which publishes a phase cell only
        // for a Normal run with an active contract — now cleared, so the cell
        // is removed and a success can no longer read as UNVERIFIED.
        self.set_phase(Phase::Verified);
        self.journal_append(
            JournalEvent::ContractCompleted {
                approval_id: approval_id.to_owned(),
                call,
            },
            true,
        );
        self.journal_snapshot(true);
    }

    pub(crate) fn set_pending_transition(&self, message: String) {
        *self
            .pending_transition
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(message);
    }

    pub(crate) fn take_pending_transition(&self) -> Option<String> {
        self.pending_transition
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .take()
    }
}
