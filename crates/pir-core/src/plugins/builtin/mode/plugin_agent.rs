use super::*;

impl AgentPlugin for ModePlugin {
    fn info(&self) -> &PluginInfo {
        &self.info
    }

    fn register(&self, ctx: &mut RegistrationContext<'_>) -> anyhow::Result<()> {
        // `submit_plan` is NOT registered here. It belongs to the mode that
        // accepts plans (`builtin:plan` registers it), so a build or a plan
        // without that plugin has no phantom plan tool in its available set.
        // `submit_evidence` is the opposite: any mode may declare an evidence
        // spec, so the mode host registers one tool and the `tool_call` gate
        // enforces whether it is callable.
        ctx.register_tool(Arc::new(SubmitEvidenceTool));
        let state = Arc::clone(&self.state);
        let handler: CommandHandler = Arc::new(move |args: &str| {
            let state = Arc::clone(&state);
            let args = args.to_owned();
            Box::pin(async move { handle_mode_command(&state, &args) })
        });
        ctx.register_command_full(
            COMMAND_NAME,
            Some(
                // Deliberately no mode labels: which modes exist is whatever
                // the loaded plugins define, so a fixed list here would
                // advertise modes a host may not have (and miss a plugin's).
                // `/mode` with no argument lists them from the registry.
                "Switch the session's mode: /mode <label> | normal | auto [--force]. \
                 A restricting mode blocks direct mutations and narrows the tool surface; \
                 a mode that accepts plans exits by submitting one. Run /approvals to decide \
                 pending approvals. Use --force to leave a busy session in an emergency.",
            ),
            Some("<label>|normal|auto [--json] [--force]"),
            true,
            Some(CommandBackend::Rust(handler)),
        );
        let settings_state = Arc::clone(&self.state);
        let settings_handler: CommandHandler = Arc::new(move |args: &str| {
            let state = Arc::clone(&settings_state);
            let args = args.to_owned();
            Box::pin(async move { handle_foreman_command(&state, &args).await })
        });
        ctx.register_command_full(
            FOREMAN_COMMAND_NAME,
            Some(
                "Foreman panel and settings: /foreman [panel|status|report|clean] or \
                 /foreman worktree on|off, /foreman router inline|process, \
                 /foreman approvals auto|manual",
            ),
            Some("[panel|status|report|clean|worktree|router|approvals]"),
            false,
            Some(CommandBackend::Rust(settings_handler)),
        );
        let approvals_state = Arc::clone(&self.state);
        let approvals_handler: CommandHandler = Arc::new(move |args: &str| {
            let state = Arc::clone(&approvals_state);
            let args = args.to_owned();
            Box::pin(async move { handle_approvals_command(&state, &args).await })
        });
        ctx.register_command_full(
            APPROVALS_COMMAND_NAME,
            Some("Review pending foreman worker and plan approvals"),
            None,
            false,
            Some(CommandBackend::Rust(approvals_handler)),
        );
        // `/check` exists because `--check` had no exit: the flag persisted a
        // command into `<session>.checks.json` forever, and a session started
        // with the wrong check could never drop or replace it without deleting
        // the sidecar by hand.
        let check_state = Arc::clone(&self.state);
        let check_handler: CommandHandler = Arc::new(move |args: &str| {
            let state = Arc::clone(&check_state);
            let args = args.to_owned();
            Box::pin(async move { handle_check_command(&state, &args) })
        });
        ctx.register_command_full(
            CHECK_COMMAND_NAME,
            Some(
                "Inspect or change the session's declared verification command: \
                 /check | /check set <command> | /check clear",
            ),
            Some("[set <command>|clear]"),
            false,
            Some(CommandBackend::Rust(check_handler)),
        );
        // `ctrl+shift+m` opens the full-screen panel. The shortcut and the
        // `/foreman panel` command share one opener: a keyboard user learns the
        // chord from the band's hint, and a user who prefers typing has the
        // same surface under a name.
        let shortcut_state = Arc::clone(&self.state);
        let shortcut: crate::plugins::ShortcutHandler = Arc::new(move || {
            let state = Arc::clone(&shortcut_state);
            Box::pin(async move {
                open_foreman_panel(&state).await;
                CommandOutcome {
                    ok: true,
                    error: None,
                }
            })
        });
        ctx.register_shortcut(
            FOREMAN_PANEL_SHORTCUT,
            Some("Open the foreman mode panel"),
            Some(ShortcutBackend::Rust(shortcut)),
        );
        Ok(())
    }

    fn events(&self) -> EventInterest {
        EventInterest::List(vec![
            "session_start".to_owned(),
            "before_agent_start".to_owned(),
            "tool_call".to_owned(),
            // Prose fallback: a plan written as text instead of a
            // `submit_plan` call gets one nudge to submit it.
            "agent_end".to_owned(),
            // The normal band's `running <tool>` segment. Both frames carry a
            // plain `toolName`, so the handler stores a name and repaints; the
            // end frame clears the segment when the call that named itself
            // finishes. This is the only native declaration of these events
            // beyond the phone bridge, so the loop's observer check turns the
            // args payload on for interactive runs — which already build it
            // for the host sink — while a store-less embedder without a sink
            // keeps the fast path through `handles_event_now`.
            "tool_execution_start".to_owned(),
            "tool_execution_end".to_owned(),
            "agent_before_settle".to_owned(),
            // Main-agent usage for the panel's Usage line and the delivery
            // report. Only a governed session (a mode or a contract) books it.
            "message_end".to_owned(),
        ])
    }

    fn handles_event_now(&self, event: &str) -> bool {
        // The settle boundary serializes the whole transcript before the
        // handlers run. Only foreman and Normal runs carrying an approved
        // execution contract have a settle handler; ordinary normal/plan
        // sessions keep the no-handler fast path.
        if event == "message_end" {
            return !self.state.mode().is_normal() || self.state.active_contract().is_some();
        }
        event != "agent_before_settle"
            || self.state.active_definition().is_some_and(|definition| {
                definition.wants_settle_handler || definition.evidence.is_some()
            })
            || (self.state.mode().is_normal() && self.state.active_contract().is_some())
    }

    fn hidden_tool_declarations(&self) -> Vec<String> {
        // Two jobs, both narrowing what the model is TOLD rather than what it
        // can call:
        //
        // 1. A proactive version of the `tool_call` gate: foreman/plan never
        //    see the tools they cannot use, so a well-behaved model never
        //    wastes a turn on a call that would be blocked. The hard gate stays
        //    as the execution fence for a model that guesses a hidden name.
        // 2. D5's lane narrowing: a small or medium task is not advertised the
        //    tools it is unlikely to need. Every one of them stays active and
        //    callable, and `tool_search` stays declared in the lane's own set,
        //    so a task that turns out to need one can still reach it.
        let mode = self.state.mode();
        let Some(context) = self.state.context() else {
            return Vec::new();
        };
        if !context.is_active() {
            return Vec::new();
        }
        let Some(session) = context.session() else {
            return Vec::new();
        };
        let lane_set = self.state.lane_declared_set();
        // The definition decides: a restricting mode hides everything it does
        // not allow, the baseline hides only what the lane itself chose not to
        // advertise. Nothing here knows a mode by name.
        let definition = self
            .state
            .definition(mode.label())
            .filter(|definition| definition.read_only);
        let accepts_plans = self
            .state
            .active_definition()
            .is_some_and(|definition| definition.accepts_plans);
        // The evidence tool exists only while a definition names it; the mode
        // host registers the tool for every mode, so the declaration is the
        // gate that keeps a normal/plan session from seeing it.
        let evidence_tool = self
            .state
            .active_definition()
            .and_then(|definition| definition.evidence)
            .map(|spec| spec.tool);
        // The progress tool is a normal-mode surface under an approved plan.
        // In a restrictive mode the definition's fence decides; plan mode has
        // no contract anyway and foreman delegates.
        let plan_step_armed = self.state.mode().is_normal() && self.state.plan_step_armed();
        session
            .all_tools()
            .iter()
            .filter(|tool| {
                let name = tool.name.as_str();
                // The approval-exit tool is callable only under the mode that
                // accepts plans; the hard gate refuses it everywhere else, so
                // never advertise it there either.
                if name == pir_builtin_mode::SUBMIT_PLAN_TOOL && !accepts_plans {
                    return true;
                }
                if name == pir_builtin_mode::SUBMIT_EVIDENCE_TOOL && evidence_tool != Some(name) {
                    return true;
                }
                // The progress tool only means something while an approved
                // plan is executing. It is registered unconditionally (the
                // plan plugin owns it), so hiding its declaration is how "no
                // plan, no tool" is expressed.
                if name == pir_builtin_mode::PLAN_STEP_TOOL && definition.is_none() {
                    // Armed: never hide it, not even by a lane's narrow set —
                    // the model must be able to report the approved plan's
                    // steps. A restrictive definition still decides below.
                    return !plan_step_armed;
                }
                match &definition {
                    Some(definition) => !definition.allows_tool(name),
                    None => lane_set
                        .as_ref()
                        .is_some_and(|allowed| !allowed.contains(name)),
                }
            })
            .map(|tool| tool.name.clone())
            .collect()
    }

    fn required_active_tools(&self) -> Option<Vec<String>> {
        // `PerformanceProfile::Efficient` narrows the ACTIVE set to
        // `read/bash/edit/write`. A `Direct` tool outside the active set is not
        // callable at all, so an efficient foreman session cannot delegate —
        // the one tool its whole contract depends on is gone. A lane knows the
        // mode and a profile does not, so the mode insists.
        //
        // Only the mode-appropriate allowlist: in normal mode the lane narrows
        // the DECLARATION instead (`hidden_tool_declarations`), which leaves
        // every tool callable and only stops advertising it.
        //
        // An armed execution contract additionally insists on `plan_step`:
        // the model must be able to report checklist progress, and the tool is
        // not default-active (no plan, no tool).
        let contract_armed = self.state.mode().is_normal() && self.state.plan_step_armed();
        let mut names: Vec<String> = self
            .state
            .active_definition()
            .filter(|definition| definition.read_only)
            .map(|definition| {
                definition
                    .allowed_tools
                    .iter()
                    .map(|name| (*name).to_owned())
                    .collect()
            })
            .unwrap_or_default();
        if contract_armed
            && !names
                .iter()
                .any(|name| name == pir_builtin_mode::PLAN_STEP_TOOL)
        {
            names.push(pir_builtin_mode::PLAN_STEP_TOOL.to_owned());
        }
        // The evidence exit surface must stay active under a narrowing profile
        // too: a mode whose gate demands a submission cannot have the one tool
        // that submits it inactive.
        if let Some(spec) = self
            .state
            .active_definition()
            .and_then(|definition| definition.evidence)
        {
            if !names.iter().any(|name| name == spec.tool) {
                names.push(spec.tool.to_owned());
            }
        }
        if names.is_empty() {
            None
        } else {
            Some(names)
        }
    }

    fn on_event<'a>(&'a self, mut event: PluginEvent<'a>) -> PluginFuture<'a, PluginEventOutcome> {
        Box::pin(async move {
            match event.name.as_ref() {
                "session_start" => {
                    // Restore this session's persisted mode. A new session
                    // has no sidecar and starts normal; a resumed/reloaded
                    // session restores foreman/plan and reconstructs the gate
                    // from its transcript.
                    //
                    // A host may start the session lazily on its first prompt,
                    // after the embedder already switched modes (`Agent::set_mode`
                    // is `/mode` on a not-yet-started session). That explicit
                    // choice is newer than anything persisted, so `startup` must
                    // not restore over it.
                    let keep_live_mode = event.str_field("reason") == Some("startup")
                        && self.state.user_chose_mode()
                        && self.state.active_definition().is_some();
                    let context = self.state.context();
                    if keep_live_mode {
                        self.state.refresh_mode_definitions();
                    } else if let Some(context) =
                        context.as_ref().filter(|context| context.is_active())
                    {
                        self.state.restore_from_context(context);
                    } else {
                        self.state.close_journal();
                        self.state.set_mode_silent(ModeId::normal());
                        self.state.reset_gate();
                        self.state.clear_approvals();
                        self.state.set_phase_silent(Phase::Idle);
                    }
                    // Declared checks: `--check` on this invocation wins, else the session's
                    // own persisted list. A resumed task keeps the check it was
                    // started with, which is the whole point of persisting it.
                    let from_env = ModeState::take_declared_checks_from_env();
                    if !from_env.is_empty() {
                        self.state.set_declared_checks(from_env.clone());
                        self.state.set_check_source(CheckSource::Flag);
                        if let Some(context) =
                            context.as_ref().filter(|context| context.is_active())
                        {
                            // An explicit `--check` replaces whatever was
                            // persisted, source included: the human's flag is
                            // the producer now, and leaving a stale
                            // `planned_task` marker would let the ledger claim
                            // a guarantee this session no longer has.
                            persist_declared_checks(context, &from_env, CheckSource::Flag);
                        }
                    } else if let Some(context) =
                        context.as_ref().filter(|context| context.is_active())
                    {
                        let (checks, source) = persisted_declared_checks_with_source(context);
                        self.state.set_declared_checks(checks);
                        self.state.set_check_source(source);
                    }
                    self.state.refresh_status();
                    PluginEventOutcome::None
                }
                "before_agent_start" => {
                    // A new run starts with no submission; a user prompt also
                    // resets the one-nudge budget. The nudge's own follow-up
                    // run keeps the budget so a model that ignores it cannot
                    // loop.
                    self.state
                        .plan_submit_seen
                        .store(false, std::sync::atomic::Ordering::SeqCst);
                    if event.payload.get("messageType").and_then(Value::as_str) == Some("user") {
                        self.state
                            .plan_prose_nudges
                            .store(0, std::sync::atomic::Ordering::SeqCst);
                    }
                    // Every prompt is a task boundary for the declared-check
                    // floor: `complete_contract` retires a satisfied contract,
                    // so a multi-prompt session would lose the floor after the
                    // first success without re-arming here.
                    if let Some(context) = self.state.context() {
                        if context.is_active() {
                            // A task that ended UNVERIFIED in this session is
                            // settled into the D2b sidecar before sizing reads
                            // it, so the failure is visible to the very next
                            // task rather than one prompt late.
                            let failed = self.state.settle_unverified_attempt(&context);
                            let user_prompt =
                                event.payload.get("messageType").and_then(Value::as_str)
                                    == Some("user");
                            if user_prompt {
                                // D4: a lane that has now failed twice escalates
                                // one rung before the next task is sized. It
                                // replaces the chosen lane outright, because D3
                                // would otherwise keep the failing one for the
                                // rest of the session.
                                self.state.escalate_after_failure(&context, failed);
                                // Then reopen the gate for the task this prompt
                                // starts. Order is load-bearing: the settlement
                                // above keys off `Phase::Unverified`, which this
                                // clears.
                                self.state.begin_attempt();
                            }
                            // Auto lane selection runs before the floor arms,
                            // so a Large task is already in foreman when the
                            // floor asks whether it may arm (it may not, in a
                            // gated lane).
                            self.state.maybe_choose_lane(&event, &context);
                            self.state.arm_declared_check_floor(&context);
                        }
                    }
                    let transition = self.state.take_pending_transition();
                    let mode = self.state.mode();
                    let outcome = if let Some(definition) = self.state.definition(mode.label()) {
                        // The definition owns both halves of the contract: the
                        // section key it writes into and the text it writes.
                        let prompt = definition.prompt_for(&self.state.settings());
                        mode_prompt(event, &definition.section, &prompt)
                    } else {
                        match self.state.active_contract() {
                            // A declared-check floor has an empty plan. The
                            // model still has to be told which command
                            // satisfies the gate (matching is verbatim), so
                            // the verification list is injected on its own.
                            Some(contract) if contract.plan.trim().is_empty() => {
                                match contract.verification.as_ref() {
                                    Some(verification) if !verification.display().is_empty() => {
                                        let mut prompt = String::from(DECLARED_CHECK_PROMPT_HEAD);
                                        prompt.push_str(
                                            "Verification criteria: run one of these \
                                                         commands EXACTLY (no rewriting):\n",
                                        );
                                        prompt.push_str(verification.display().trim());
                                        prompt.push_str(DECLARED_CHECK_PROMPT_TAIL);
                                        mode_prompt(event, EXECUTION_CONTRACT_SECTION, &prompt)
                                    }
                                    _ => PluginEventOutcome::None,
                                }
                            }
                            Some(contract) => {
                                let mut prompt = String::from(EXECUTION_CONTRACT_PROMPT_HEAD);
                                prompt.push_str("Approval: ");
                                prompt.push_str(
                                    contract.approval_id.as_deref().unwrap_or("approved"),
                                );
                                prompt.push('\n');
                                prompt.push_str(&plan_summary(contract.plan.trim()));
                                prompt.push_str(
                                    "\nThe full plan is in the approval message earlier in this \
                                     conversation. Bounded excerpt for resume/context safety:\n",
                                );
                                prompt.push_str(&truncate_chars(
                                    contract.plan.trim(),
                                    MAX_CONTRACT_PLAN_PROMPT_CHARS,
                                ));
                                // The checklist is the surface `plan_step` acts
                                // on, and its ordinals are the tool's `id`s. The
                                // prose above is free-form: a plan can be written
                                // without numbers, or the plan message can fall out
                                // of the context window. Spell the authoritative
                                // list out so a resumed run does not have to guess
                                // which ordinal means which step.
                                append_contract_tasks(&mut prompt, &contract.tasks);
                                if let Some(verification) = contract.verification.as_ref() {
                                    let text = verification.display();
                                    if !text.trim().is_empty() {
                                        prompt.push_str(
                                            "\n\nVerification criteria: run one of these commands \
                                             EXACTLY (no rewriting):\n",
                                        );
                                        prompt.push_str(text.trim());
                                    }
                                }
                                prompt.push_str(EXECUTION_CONTRACT_PROMPT_TAIL);
                                mode_prompt(event, EXECUTION_CONTRACT_SECTION, &prompt)
                            }
                            _ => PluginEventOutcome::None,
                        }
                    };
                    with_transition(outcome, transition)
                }
                "agent_end" => {
                    self.maybe_nudge_prose_plan(&event);
                    PluginEventOutcome::None
                }
                "tool_call" => {
                    let mode = self.state.mode();
                    let Some(tool_name) = event.tool_name().map(str::to_owned) else {
                        return PluginEventOutcome::None;
                    };
                    let tool = tool_name.as_str();
                    let definition = self.state.definition(mode.label());
                    let accepts_plans = definition
                        .as_ref()
                        .is_some_and(|definition| definition.accepts_plans);
                    // The plan tool exists only while the mode that produces
                    // plans is active. The hard gate stays even when the tool is
                    // hidden from the declaration: a model that guesses the name
                    // must not reach an approval queue nobody armed.
                    if tool == pir_builtin_mode::SUBMIT_PLAN_TOOL && !accepts_plans {
                        return PluginEventOutcome::ToolCall {
                            block: true,
                            reason: Some(
                                "submit_plan is only available in plan mode (/mode plan)."
                                    .to_owned(),
                            ),
                            terminate: false,
                        };
                    }
                    // `plan_step` only exists while an approved plan is
                    // executing, or while a just-completed plan still has
                    // steps to tick. The declaration gate hides it; this is
                    // the execution fence for a model that guesses the name.
                    if tool == pir_builtin_mode::PLAN_STEP_TOOL && !self.state.plan_step_armed() {
                        return PluginEventOutcome::ToolCall {
                            block: true,
                            reason: Some(
                                "plan_step is only available while an approved plan is executing."
                                    .to_owned(),
                            ),
                            terminate: false,
                        };
                    }
                    if mode.is_normal() {
                        // A contract-backed Normal run may still delegate to a
                        // worker. Track worker generations so new output
                        // invalidates earlier verification evidence (the same
                        // rule the foreman gate uses), without applying the
                        // foreman read-only fence to ordinary Normal sessions.
                        if self.state.active_contract().is_some() && tool == "subagent" {
                            let call_id =
                                event.str_field("toolCallId").unwrap_or_default().to_owned();
                            let agents = event
                                .payload
                                .get("input")
                                .map(|input| subagent_agents(input))
                                .unwrap_or_default();
                            let agents: Vec<String> =
                                agents.into_iter().map(str::to_owned).collect();
                            // A contract-backed Normal run keeps the built-in
                            // judge: the contract gate is foreman's, so its
                            // worker/judge split is too.
                            if pir_builtin_mode::has_worker(&agents) {
                                self.state.record_subagent_agents(
                                    Some(&call_id),
                                    &agents,
                                    "reviewer",
                                );
                            }
                        }
                        return PluginEventOutcome::None;
                    }
                    // Plan-mode exit surface: submit the plan for approval.
                    // The tool call is blocked (never executed) while the
                    // approval queue takes over; the same select/follow-up
                    // machinery as foreman worker approvals drives the result.
                    if accepts_plans && tool == pir_builtin_mode::SUBMIT_PLAN_TOOL {
                        let call_id = event.str_field("toolCallId").unwrap_or_default().to_owned();
                        let plan = event
                            .payload
                            .get("input")
                            .and_then(|input| input.get("plan"))
                            .and_then(Value::as_str)
                            .unwrap_or_default()
                            .trim()
                            .to_owned();
                        if plan.is_empty() {
                            return PluginEventOutcome::ToolCall {
                                block: true,
                                reason: Some(
                                    "submit_plan requires a non-empty `plan` string with the \
                                     ordered steps, files, risks and verification."
                                        .to_owned(),
                                ),
                                terminate: false,
                            };
                        }
                        let verification = parse_verification(
                            event
                                .payload
                                .get("input")
                                .and_then(|input| input.get("verification")),
                        );
                        if verification.is_none() {
                            return PluginEventOutcome::ToolCall {
                                block: true,
                                reason: Some(
                                    "submit_plan requires `verification` as a non-empty array of \
                                     shell command strings that will be run verbatim (for \
                                     example [\"cargo test\"]). Free-form prose is not accepted."
                                        .to_owned(),
                                ),
                                terminate: false,
                            };
                        }
                        if let Some(vacuous) =
                            verification.as_ref().and_then(vacuous_verification_command)
                        {
                            return PluginEventOutcome::ToolCall {
                                block: true,
                                reason: Some(format!(
                                    "submit_plan got the always-succeeding command `{vacuous}` \
                                     as its verification. A check that cannot fail proves \
                                     nothing, and the approval queue would auto-verify the \
                                     plan. Name a command that actually exercises the \
                                     deliverable (a test, a build, or the program's startup \
                                     and first execution cycle)."
                                )),
                                terminate: false,
                            };
                        }
                        let tasks = parse_plan_tasks(
                            event
                                .payload
                                .get("input")
                                .and_then(|input| input.get("tasks")),
                        );
                        if tasks.is_empty() {
                            return PluginEventOutcome::ToolCall {
                                block: true,
                                reason: Some(
                                    "submit_plan requires `tasks` as a non-empty ordered array of \
                                     {subject} steps; the checklist is what the panel and the \
                                     execution run track. Write one deliverable-sized step per \
                                     entry."
                                        .to_owned(),
                                ),
                                terminate: false,
                            };
                        }
                        if let Some(duplicate) = duplicate_task_subject(&tasks) {
                            return PluginEventOutcome::ToolCall {
                                block: true,
                                reason: Some(format!(
                                    "submit_plan got two steps with the same subject \
                                     (`{duplicate}`). Each step must be distinct so plan_step \
                                     can identify it by its ordinal."
                                )),
                                terminate: false,
                            };
                        }
                        let input = event.payload.get("input");
                        let details = pir_builtin_mode::PlanDetails {
                            approach: input
                                .and_then(|input| input.get("approach"))
                                .and_then(Value::as_str)
                                .map(str::trim)
                                .filter(|approach| !approach.is_empty())
                                .map(str::to_owned),
                            files: input
                                .and_then(|input| input.get("files"))
                                .and_then(Value::as_array)
                                .map(|items| {
                                    items
                                        .iter()
                                        .filter_map(|item| {
                                            let path = item
                                                .get("path")
                                                .and_then(Value::as_str)
                                                .map(str::trim)
                                                .filter(|path| !path.is_empty())?;
                                            Some(pir_builtin_mode::PlanFileEntry {
                                                path: path.to_owned(),
                                                change: item
                                                    .get("change")
                                                    .and_then(Value::as_str)
                                                    .unwrap_or_default()
                                                    .trim()
                                                    .to_owned(),
                                            })
                                        })
                                        .collect()
                                })
                                .unwrap_or_default(),
                            diff: input
                                .and_then(|input| input.get("diff"))
                                .and_then(Value::as_str)
                                .map(str::trim)
                                .filter(|diff| !diff.is_empty())
                                .map(str::to_owned),
                        };
                        let (id, created) = match self.state.submit_plan(
                            &call_id,
                            &plan,
                            verification,
                            tasks,
                            details,
                        ) {
                            ApprovalRequestOutcome::Accepted { id, created } => (id, created),
                            ApprovalRequestOutcome::QueueFull => {
                                return PluginEventOutcome::ToolCall {
                                        block: true,
                                        reason: Some(
                                            "Foreman approval queue is full (64 pending). Decide pending \
                                             approvals with `/approvals` (or ctrl+shift+m) before \
                                             submitting another plan; this plan was NOT queued. End your \
                                             turn until decisions arrive."
                                                .to_owned(),
                                        ),
                                        terminate: false,
                                    };
                            }
                        };
                        self.state
                            .plan_submit_seen
                            .store(true, std::sync::atomic::Ordering::SeqCst);
                        if created {
                            // Open the plan panel immediately so the user can
                            // decide without hunting for a chord. The plan
                            // plugin owns the panel and ignores this when the
                            // host has no UI.
                            #[cfg(feature = "plan")]
                            if let Some(events) = self
                                .state
                                .context()
                                .and_then(|context| context.events_arc())
                            {
                                events.emit(
                                    crate::plugins::builtin::mode::channels::PLAN_PANEL_OPEN_CHANNEL,
                                    serde_json::json!({ "id": id, "source": "submit_plan" }),
                                );
                            }
                            self.state.notify_level(
                                NotifyLevel::Warning,
                                &format!(
                                    "PLAN APPROVAL: plan `{id}` is waiting. Decide in the plan \
                                     panel (a approve / d deny / r request changes), or run \
                                     /approvals / /plan approve {id} / /plan deny {id} <feedback>. \
                                     End your turn now; the decision arrives as a follow-up (no \
                                     sleeping/polling)."
                                ),
                            );
                        }
                        return PluginEventOutcome::ToolCall {
                            block: true,
                            reason: Some(plan_approval_block_reason(&id)),
                            terminate: false,
                        };
                    }
                    // Evidence submission: a mode with an `EvidenceSpec`
                    // requires the agent to submit its verdict through this
                    // tool. Invalid shapes are blocked so the model can retry
                    // in the same turn; a valid call is recorded and allowed to
                    // run (the tool's own `run` only acknowledges).
                    let evidence_spec = definition
                        .as_ref()
                        .and_then(|definition| definition.evidence);
                    if tool == pir_builtin_mode::SUBMIT_EVIDENCE_TOOL
                        || evidence_spec.is_some_and(|spec| spec.tool == tool)
                    {
                        if !evidence_spec.is_some_and(|spec| spec.tool == tool) {
                            return PluginEventOutcome::ToolCall {
                                block: true,
                                reason: Some(
                                    "submit_evidence is only available in a mode that requires \
                                     submitted evidence (for example /mode foreman)."
                                        .to_owned(),
                                ),
                                terminate: false,
                            };
                        }
                        let input = event.payload.get("input").unwrap_or(&Value::Null);
                        let verdict = input
                            .get("verdict")
                            .and_then(Value::as_str)
                            .unwrap_or_default();
                        let summary = input
                            .get("summary")
                            .and_then(Value::as_str)
                            .unwrap_or_default()
                            .trim();
                        let pass = match verdict {
                            "pass" => true,
                            "fail" => false,
                            _ => {
                                return PluginEventOutcome::ToolCall {
                                    block: true,
                                    reason: Some(
                                        "submit_evidence requires `verdict` to be exactly \
                                         \"pass\" or \"fail\"."
                                            .to_owned(),
                                    ),
                                    terminate: false,
                                };
                            }
                        };
                        if summary.is_empty() {
                            return PluginEventOutcome::ToolCall {
                                block: true,
                                reason: Some(
                                    "submit_evidence requires a non-empty `summary`: what was \
                                     actually run or inspected and what it proved."
                                        .to_owned(),
                                ),
                                terminate: false,
                            };
                        }
                        // `checks` are validated for shape here; whether each
                        // cited call actually exists, succeeded and ran after
                        // the last change is read from the transcript at the
                        // settle gate (a `tool_call` carries no transcript).
                        let mut checks = Vec::new();
                        if let Some(rows) = input.get("checks").and_then(Value::as_array) {
                            for row in rows {
                                let claim = row
                                    .get("claim")
                                    .and_then(Value::as_str)
                                    .unwrap_or_default()
                                    .trim()
                                    .to_owned();
                                if claim.is_empty() {
                                    return PluginEventOutcome::ToolCall {
                                        block: true,
                                        reason: Some(
                                            "submit_evidence: every entry in `checks` needs a \
                                             non-empty `claim` saying what it proves."
                                                .to_owned(),
                                        ),
                                        terminate: false,
                                    };
                                }
                                let tool_call_ids: Vec<String> = row
                                    .get("toolCallIds")
                                    .and_then(Value::as_array)
                                    .map(|ids| {
                                        ids.iter()
                                            .filter_map(Value::as_str)
                                            .map(str::to_owned)
                                            .collect()
                                    })
                                    .unwrap_or_default();
                                checks.push(EvidenceCheck {
                                    claim,
                                    tool_call_ids,
                                    verdict: None,
                                });
                            }
                        }
                        self.state.record_evidence(pass, summary, checks);
                        return PluginEventOutcome::None;
                    }
                    // The definition draws the direct-tool fence. `None` is the
                    // baseline, which restricts nothing.
                    if !definition
                        .as_ref()
                        .is_none_or(|definition| definition.allows_tool(tool))
                    {
                        let label = mode_label_sentence_case(mode.label());
                        return PluginEventOutcome::ToolCall {
                            block: true,
                            reason: Some(if accepts_plans {
                                format!(
                                    "{label} mode: direct tool `{tool}` is blocked. Investigate \
                                     with read-only tools and produce a plan."
                                )
                            } else {
                                format!(
                                    "{label} mode: direct tool `{tool}` is blocked. Delegate this \
                                     work to a subagent, or use a read-only tool."
                                )
                            }),
                            terminate: false,
                        };
                    }
                    if definition
                        .as_ref()
                        .is_some_and(|definition| definition.accepts_plans && tool == "bash")
                    {
                        let command = event
                            .payload
                            .get("input")
                            .and_then(|input| input.get("command"))
                            .and_then(Value::as_str)
                            .unwrap_or_default();
                        if let Some(violation) = pir_builtin_mode::readonly_bash_violation(command)
                        {
                            return PluginEventOutcome::ToolCall {
                                block: true,
                                reason: Some(format!(
                                    "Plan mode allows only read-only shell commands: {violation}. \
                                     Use `git status|diff|log|show`, `ls`, `pwd`, or read files \
                                     with the read tool; delegate anything else."
                                )),
                                terminate: false,
                            };
                        }
                    }
                    if definition.as_ref().is_some_and(|definition| {
                        definition.subagent == SubagentPolicy::ReadOnlyChildren
                            && tool == "subagent"
                    }) {
                        let agents = event
                            .payload
                            .get("input")
                            .map(subagent_agents)
                            .unwrap_or_default();
                        if let Some(agent) = agents
                            .iter()
                            .find(|agent| !matches!(**agent, "scout" | "planner" | "reviewer"))
                        {
                            return PluginEventOutcome::ToolCall {
                                block: true,
                                reason: Some(format!(
                                    "Plan mode: subagent `{agent}` is not read-only. Use scout, \
                                     planner, or reviewer, and produce a plan instead of executing."
                                )),
                                terminate: false,
                            };
                        }
                        // HARD read-only fence: the built-in scout/reviewer carry
                        // `bash` in their own frontmatter, so merely allowing
                        // their NAMES is not enough. Override every child task's
                        // tool allowlist with a read-only set so even a model
                        // that tries `bash` inside a subagent cannot mutate.
                        if let Some(input) = event.payload.get_mut("input") {
                            force_readonly_subagent_tools(input);
                        }
                    }
                    if definition.as_ref().is_some_and(|definition| {
                        definition.subagent == SubagentPolicy::Delegate && tool == "subagent"
                    }) {
                        let agents: Vec<String> = event
                            .payload
                            .get("input")
                            .map(subagent_agents)
                            .unwrap_or_default()
                            .into_iter()
                            .map(str::to_owned)
                            .collect();
                        let judge_agent = self.state.judge_agent();
                        let has_worker =
                            pir_builtin_mode::has_worker_other_than(&agents, &judge_agent);
                        let settings = self.state.settings();
                        let call_id = event.str_field("toolCallId").unwrap_or_default().to_owned();
                        let worker_input = event.payload.get("input").unwrap_or(&Value::Null);
                        let worker_approval_id = approval_id(worker_input);
                        if settings.approvals == ApprovalMode::Manual
                            && !self.state.take_allow_for(&worker_approval_id)
                        {
                            let (id, created) = match self
                                .state
                                .request_approval(&call_id, worker_input)
                            {
                                ApprovalRequestOutcome::Accepted { id, created } => (id, created),
                                ApprovalRequestOutcome::QueueFull => {
                                    // The cap is enforced inside the insert
                                    // lock: never silently evict a pending
                                    // approval to make room (the model would
                                    // wait forever for a decision that no
                                    // longer exists). Refuse this delegation.
                                    return PluginEventOutcome::ToolCall {
                                        block: true,
                                        reason: Some(format!(
                                            "Foreman approval queue is full (64 pending). Decide \
                                             pending approvals with `/approvals` (or ctrl+shift+m) \
                                             before delegating more; this {} call was NOT queued. \
                                             End your turn until decisions arrive.",
                                            if has_worker { "worker" } else { "reviewer" }
                                        )),
                                        terminate: false,
                                    };
                                }
                            };
                            if created {
                                let message = if has_worker {
                                    format!(
                                        "FOREMAN APPROVAL: worker delegation `{id}` is waiting. \
                                         Press ctrl+shift+m to decide (a/d/r), or run /approvals. \
                                         End your turn now; the decision arrives as a follow-up (no \
                                         sleeping/polling)."
                                    )
                                } else {
                                    format!(
                                        "REVIEWER APPROVAL: reviewer/judge delegation `{id}` is \
                                         waiting (the judge may run bounded checks with bash). \
                                         Press ctrl+shift+m to decide (a/d/r), or run /approvals. \
                                         End your turn now; the decision arrives as a follow-up (no \
                                         sleeping/polling)."
                                    )
                                };
                                self.state.notify_level(NotifyLevel::Warning, &message);
                            }
                            let reason = if has_worker {
                                approval_block_reason(&id, settings)
                            } else {
                                format!(
                                    "Reviewer approval pending ({id}, manual). Run /approvals in \
                                     the TUI, or `pir foreman approve {id}` for a detached \
                                     session. STOP now and end your turn: do not sleep, poll, or \
                                     keep working. After approval a follow-up message starts a new \
                                     run; retry the same reviewer delegation there."
                                )
                            };
                            return PluginEventOutcome::ToolCall {
                                block: true,
                                reason: Some(reason),
                                terminate: false,
                            };
                        }
                        if let Some(input) = event.tool_call_input_mut() {
                            apply_foreman_routing(input, settings, has_worker);
                            if !has_worker {
                                // Judge-only calls run without approval in
                                // AUTO mode and through the reviewer approval
                                // above in MANUAL mode; either way they may
                                // never carry write-capable tools. The
                                // built-in reviewer gets its fixed set; a
                                // mode's own judge keeps its agent file's
                                // tools minus the write-capable ones.
                                fence_judge_subagent_tools(input, &judge_agent);
                            }
                        }
                        self.state
                            .record_subagent_agents(Some(&call_id), &agents, &judge_agent);
                    }
                    PluginEventOutcome::None
                }
                "tool_execution_start" | "tool_execution_end" => {
                    // The normal band's `running <tool>` segment: track the
                    // call in flight so a long bash/edit has a name on screen
                    // after the transcript scrolled it away. Nested calls
                    // (`parentToolCallId`) are subagent internals — the
                    // top-level call that started them already names the work,
                    // and an inner call finishing must not clear it.
                    if event.payload.get("parentToolCallId").is_some() {
                        return PluginEventOutcome::None;
                    }
                    let call_id = event.str_field("toolCallId").unwrap_or_default();
                    let tool_name = event.str_field("toolName").unwrap_or_default();
                    if tool_name.is_empty() {
                        return PluginEventOutcome::None;
                    }
                    let next = if event.name.as_ref() == "tool_execution_start" {
                        Some((tool_name.to_owned(), call_id.to_owned()))
                    } else {
                        None
                    };
                    let changed = {
                        let mut current = self
                            .state
                            .running_tool
                            .write()
                            .unwrap_or_else(std::sync::PoisonError::into_inner);
                        match &next {
                            Some(next) => {
                                let changed = current.as_ref() != Some(next);
                                *current = Some(next.clone());
                                changed
                            }
                            // Only the call that named itself clears the row;
                            // an end frame for an earlier call must not blank a
                            // newer one that started while it ran.
                            None => match current.as_ref() {
                                Some((_, current_call)) if current_call == call_id => {
                                    *current = None;
                                    true
                                }
                                _ => false,
                            },
                        }
                    };
                    if changed {
                        self.state.refresh_status();
                    }
                    PluginEventOutcome::None
                }
                "agent_before_settle" => match self.state.gate_continuation(event.payload) {
                    Some(result) => PluginEventOutcome::Generic(result),
                    None => PluginEventOutcome::None,
                },
                "message_end" => {
                    // Book the main agent's usage for the panel and report.
                    // `handles_event_now` is consulted by the loop's
                    // `has_native_handlers` check, but a dispatch path that
                    // walks every subscriber (the hosted/tool seam, or another
                    // plugin subscribing to `message_end`) reaches this arm
                    // anyway; guard here so a normal session without a contract
                    // never books usage.
                    if self.state.mode().is_normal() && self.state.active_contract().is_none() {
                        return PluginEventOutcome::None;
                    }
                    if let Some(usage) = assistant_usage(event.payload) {
                        let (input, output, cache_read, cache_write, cost) = usage;
                        self.state
                            .add_main_usage(input, output, cache_read, cache_write, cost);
                        self.state.refresh_status();
                    }
                    PluginEventOutcome::None
                }
                _ => PluginEventOutcome::None,
            }
        })
    }

    fn on_context(&self, ctx: &PluginContext) {
        let identity = self.state.session_identity();
        let next_identity = ctx
            .session()
            .map(|session| {
                (
                    session.session_id().map(|id| id.to_string()),
                    super::session_file_of(session).map(|path| path.as_ref().to_path_buf()),
                )
            })
            .unwrap_or((None, None));
        self.state.set_context(ctx.clone());
        // The mode registry is derived from the plugin list, so it is only
        // correct after the host has merged every plugin's registrations —
        // which is exactly what a bind means. Snapshot it before any mode is
        // resolved, or `restore_from_context` would see an empty registry and
        // coerce a persisted mode to the baseline.
        self.state.refresh_mode_definitions();
        // A first bind or a bind to another session reloads that session's
        // mode. A same-session rebind keeps the live gate state in memory.
        if (identity != next_identity || self.state.mode().is_normal()) && ctx.is_active() {
            self.state.restore_from_context(ctx);
        }
        self.state.set_session_identity(ctx);
        #[cfg(feature = "plan")]
        self.subscribe_plan_bus(ctx);
        #[cfg(feature = "todo")]
        self.subscribe_todo_bus(ctx);
        self.subscribe_subagent_bus(ctx);
        self.register_message_renderers(ctx);
        // `/mode` argument completion reads the live registry, so it belongs
        // to the context bind rather than `register()` (where the completion
        // service does not exist yet). First registration wins per command,
        // making a rebind idempotent.
        if let Some(services) = ctx.completions() {
            services.register_argument(
                "mode",
                Arc::new(super::completions::ModeArgumentCompletions::new(
                    Arc::clone(&self.state),
                )),
            );
        }
        self.state.refresh_status();
        self.state.refresh_approval_status();
        super::mode_commands::apply_start_plan_mode(&self.state);
    }

    fn on_reload(&self) -> PluginFuture<'_, anyhow::Result<()>> {
        Box::pin(async {
            if let Some(context) = self.state.context() {
                if context.is_active() {
                    self.state.restore_from_context(&context);
                } else {
                    self.state.close_journal();
                    self.state.set_mode_silent(ModeId::normal());
                    self.state.reset_gate();
                    self.state.clear_approvals();
                    self.state.set_phase_silent(Phase::Idle);
                }
            } else {
                self.state.close_journal();
                self.state.set_mode_silent(ModeId::normal());
                self.state.reset_gate();
                self.state.clear_approvals();
                self.state.set_phase_silent(Phase::Idle);
            }
            self.state.refresh_status();
            Ok(())
        })
    }

    fn on_shutdown(&self) -> PluginFuture<'_, anyhow::Result<()>> {
        Box::pin(async {
            // The sidecar/journal stay for a later resume; only the live
            // in-memory state is cleared.
            //
            // A run that ends while the gate still holds it (the host dropped
            // the gate's last `agent_before_settle` continuation) never
            // verified: persist that as UNVERIFIED before the shutdown
            // snapshot, so `REWORK` cannot outlive the run and be read as a
            // finished gate by a later status/exit check.
            self.state.finalize_open_gate();
            self.state.journal_snapshot(true);
            self.state.close_journal();
            self.state.set_mode_silent(ModeId::normal());
            self.state.reset_gate();
            self.state.clear_approvals();
            self.state.set_phase_silent(Phase::Idle);
            self.state.refresh_status();
            Ok(())
        })
    }

    fn as_any(&self) -> Option<&dyn std::any::Any> {
        Some(self)
    }
}
