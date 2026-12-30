use super::*;

pub(super) fn handle_mode_command(state: &ModeState, args: &str) -> CommandOutcome {
    // A mode may have been registered since this session bound (a JS
    // `pi.registerMode` from `session_start`): read the registry as it is
    // now, so `/mode <label>` finds it in the same session.
    state.adopt_late_modes();
    let trimmed = args.trim().to_ascii_lowercase();
    let force = trimmed.ends_with(" --force");
    let base = if force {
        trimmed.trim_end_matches(" --force").trim()
    } else {
        trimmed.as_str()
    };
    match base {
        "" => CommandOutcome {
            ok: true,
            error: Some(format!(
                "Current mode: {}. {}. Or /mode auto to let the task be sized and routed \
                 automatically.",
                state.mode().label(),
                mode_usage(state)
            )),
        },
        "auto" => resume_auto_lane_selection(state),
        "normal" => user_mode_switch(state, ModeId::normal(), force),
        // A machine-readable view of the registry: which modes exist, which
        // one is live, and each definition's capability flags. A script (or a
        // user piping the TUI's notice output) needs this to answer "can this
        // build enter plan?" without parsing the usage sentence.
        "--json" | "json" => CommandOutcome {
            ok: true,
            error: Some(mode_json(state)),
        },
        // Any other argument is a mode label. The registry decides whether it
        // exists, which is the whole point of plugin-defined modes: `/mode
        // audit` works the moment a plugin registers it, with no engine change.
        label if state.knows_mode(label) => {
            // Entering a mode that gates its own work is the case a busy
            // session must refuse; a plain mode can be switched mid-run the way
            // `/mode normal` always could only with `--force`.
            // Both flags are the mode's promise: a settle handler installs the
            // reviewer gate, an evidence spec installs the submission gate.
            let gated = state.definition(label).is_some_and(|definition| {
                definition.wants_settle_handler || definition.evidence.is_some()
            });
            user_mode_switch(state, ModeId::new(label), force && !gated)
        }
        // `--force` is a suffix, so strip it before declaring the label
        // unknown: `/mode plan --force` must report an unknown *mode*.
        _ => CommandOutcome {
            ok: false,
            error: Some(mode_usage(state)),
        },
    }
}

/// Abandon the active execution contract, if it belongs to `approval_id`.
///
/// The one place a contract is withdrawn (shared by `/plan clear --force` via
/// the bus and `/check clear` for a declared-check floor). Clearing is not
/// completing: the pass markers are dropped, the phase returns to `Idle` (never
/// `Verified`), and the journal records a `ContractCancelled` line so a resume
/// can tell an abandoned promise from a kept one.
pub(super) fn cancel_active_contract(
    state: &Arc<ModeState>,
    approval_id: &str,
    reason: Option<&str>,
) {
    let Some(contract) = state.active_contract() else {
        return;
    };
    // A contract with no approval id is a declared-check floor; it can only be
    // cleared by `/check clear` (which calls this with the empty id), so match
    // the ids exactly either way.
    if contract.approval_id.as_deref().unwrap_or("") != approval_id {
        return;
    }
    *state
        .active_contract
        .write()
        .unwrap_or_else(std::sync::PoisonError::into_inner) = None;
    *state
        .verification_passed_id
        .write()
        .unwrap_or_else(std::sync::PoisonError::into_inner) = None;
    *state
        .verified_call
        .write()
        .unwrap_or_else(std::sync::PoisonError::into_inner) = None;
    state.set_phase_silent(Phase::Idle);
    state.journal_append(
        JournalEvent::ContractCancelled {
            approval_id: contract.approval_id.clone(),
            reason: reason.map(str::to_owned),
        },
        true,
    );
    state.refresh_status();
}

/// `/mode --json`: the registry as one JSON object.
///
/// `mode` is the live label (`normal` included), `labels` is every enterable
/// label this session knows (`normal` first, then the definitions in
/// registration order), and `definitions` carries each definition's
/// capability flags — what a script needs to tell a read-only planning mode
/// from a delegating router without parsing prose.
pub(super) fn mode_json(state: &ModeState) -> String {
    let labels = state.mode_labels();
    let definitions: Vec<Value> = labels
        .iter()
        .filter_map(|label| state.definition(label))
        .map(|definition| {
            serde_json::json!({
                "label": definition.label.as_ref(),
                "readOnly": definition.read_only,
                "acceptsPlans": definition.accepts_plans,
                "wantsSettleHandler": definition.wants_settle_handler,
                "allowedTools": definition.allowed_tools.iter().copied().collect::<Vec<_>>(),
                "initialPhase": definition.initial_phase.label(),
                "subagent": match definition.subagent {
                    crate::plugins::mode_registry::SubagentPolicy::Delegate => "delegate",
                    crate::plugins::mode_registry::SubagentPolicy::ReadOnlyChildren => "read-only-children",
                    crate::plugins::mode_registry::SubagentPolicy::Unrestricted => "unrestricted",
                },
            })
        })
        .collect();
    let mut known: Vec<String> = vec![pir_builtin_mode::NORMAL_LABEL.to_owned()];
    known.extend(labels);
    let phases: Vec<&str> = [
        Phase::Idle,
        Phase::Planning,
        Phase::Delegating,
        Phase::Review,
        Phase::Rework,
        Phase::Verified,
        Phase::Unverified,
    ]
    .iter()
    .map(|phase| phase.label())
    .collect();
    serde_json::json!({
        "mode": state.mode().label(),
        "labels": known,
        "phase": state.phase().label(),
        "phases": phases,
        "definitions": definitions,
    })
    .to_string()
}

/// A `/mode …` the user typed: run the switch, and record the user's choice
/// only if it actually happened.
///
/// Order matters. `note_user_chose_mode` permanently disables auto selection
/// for the session, so recording it on a *refused* switch would leave a session
/// that auto-selected a lane and then lost auto selection without ever changing
/// mode.
pub(super) fn user_mode_switch(state: &ModeState, target: ModeId, force: bool) -> CommandOutcome {
    let outcome = switch_mode(state, target, force);
    if outcome.ok {
        state.leave_chosen_lane();
    }
    outcome
}

/// `/mode auto`: hand the next prompt back to the sizer.
///
/// The off switch for auto selection is any `/mode …`, which is the natural
/// one — an explicit instruction outranks a heuristic. This is the way back,
/// and it exists because otherwise a single `/mode normal` would silence the
/// sizer for the rest of the session with no way to undo it.
///
/// It is not a mode change, so it never *installs* a mode: the next prompt
/// sizes the task and routes it. It is refused while a run in flight holds a
/// guarantee, for the same reason a mid-run lane change is.
pub(super) fn resume_auto_lane_selection(state: &ModeState) -> CommandOutcome {
    if state.chosen_lane().is_some() && state.run_in_flight() {
        let lane = state
            .chosen_lane()
            .map(|choice| choice.label())
            .unwrap_or_default();
        return CommandOutcome {
            ok: false,
            error: Some(format!(
                "This task is still running in the {lane} lane. Re-enabling auto selection now \
                 would let the next prompt size and route a task that is already in flight. Let \
                 it finish first."
            )),
        };
    }
    state.clear_lane_choice();
    CommandOutcome {
        ok: true,
        error: Some(
            "Auto lane selection re-enabled for this session. The next prompt is sized and \
             routed on its own."
                .to_owned(),
        ),
    }
}

/// `--plan` startup: enter plan mode once, when the first session binds.
///
/// A process-global one-shot is deliberate: the mode plugin is per session and
/// a process-mode subagent inherits the environment, so a per-plugin flag
/// would re-enter plan inside every worker. `process.rs` removes the variable
/// across that boundary; the one-shot covers inline children.
pub(super) fn apply_start_plan_mode(state: &ModeState) {
    use std::sync::atomic::{AtomicBool, Ordering};
    static APPLIED: AtomicBool = AtomicBool::new(false);
    if APPLIED.swap(true, Ordering::SeqCst) {
        return;
    }
    if std::env::var("PIR_START_PLAN").ok().as_deref() != Some("1") {
        return;
    }
    if !state.knows_mode("plan") || !state.mode().is_normal() {
        return;
    }
    apply_mode_with_notice(
        state,
        ModeId::new("plan"),
        Some("Plan mode enabled by --plan. Investigate, then submit a plan for approval."),
    );
}

pub(super) fn switch_mode(state: &ModeState, target: ModeId, force: bool) -> CommandOutcome {
    if state.mode() == target {
        let label = target.label().to_owned();
        return CommandOutcome {
            ok: true,
            error: Some(format!("Already in {label} mode.")),
        };
    }

    // A lane that was chosen *for this task* carries a guarantee. Switching
    // away mid-run abandons it, so the switch is refused with the recorded
    // reason instead of silently changing what the run promises. An idle
    // session has nothing in flight to protect.
    if !force {
        if let Some(reason) = state.lane_switch_block_reason(&target) {
            return CommandOutcome {
                ok: false,
                error: Some(reason),
            };
        }
    }

    if let Some(context) = state.context() {
        if !context.is_active() {
            return CommandOutcome {
                ok: false,
                error: Some("Session changed while switching modes; run /mode again.".to_owned()),
            };
        }
        if let Some(session) = context.session() {
            if !session.is_idle() && !(force && target.is_normal()) {
                return CommandOutcome {
                    ok: false,
                    error: Some(BUSY_MESSAGE.to_owned()),
                };
            }
            if state
                .definition(target.label())
                .is_some_and(|definition| definition.subagent == SubagentPolicy::Delegate)
            {
                let active = session.active_tools();
                // An empty snapshot means this host does not expose active
                // tools; do not reject a mode the host may support.
                if !active.is_empty() && !active.iter().any(|name| name.as_ref() == "subagent") {
                    return CommandOutcome {
                        ok: false,
                        error: Some(
                            "Foreman mode requires the `subagent` tool to be active. \
                             Enable it or remove the tool restriction first."
                                .to_owned(),
                        ),
                    };
                }
            }
        }
    }

    state.reset_gate();
    let discarded = state.pending_approvals().len();
    if discarded > 0 {
        // This is the one path where a pending plan is genuinely abandoned;
        // restore/shutdown clear the queue without rewriting the sidecar.
        state.cancel_pending_plans();
    }
    state.clear_approvals();
    let mut notice = mode_switch_message(state, &target);
    if discarded > 0 {
        notice = format!("Discarded {discarded} pending approval(s). {notice}");
    }
    apply_mode_with_notice(state, target.clone(), Some(&notice));
    // Tell the model the rules changed. Without this, a probabilistic model
    // can keep following the previous mode's instructions that are still in
    // the transcript even though the system prompt already changed.
    state.set_pending_transition(format!(
        "MODE CHANGED to {}. This supersedes every earlier mode instruction in this conversation.\n{}",
        target.label(),
        notice
    ));
    // `apply_mode_with_notice` already posted the notice to the UI. Returning
    // it as the outcome text as well made the TUI render the very same line
    // twice (an Info notification plus the command's own Status line).
    CommandOutcome {
        ok: true,
        error: None,
    }
}

/// Perform the mode transition's state mutation and persistence without the
/// user-facing guardrails. Used by the plan-approval flow, which switches to
/// Normal while the submit-plan run is still active (the busy check would
/// otherwise reject the transition and the execution follow-up would run in
/// plan mode).
pub(super) fn apply_mode_with_notice(state: &ModeState, target: ModeId, notice: Option<&str>) {
    state.reset_gate();
    let entry_phase = state
        .definition(target.label())
        .map(|definition| definition.initial_phase)
        .unwrap_or(Phase::Idle);
    let switch_text = mode_switch_message(state, &target);
    state.set_mode(target.clone());
    state.set_phase(entry_phase);
    if let Some(context) = state.context() {
        if context.is_active() {
            persist_mode(&context, target.clone(), state.settings());
            if !target.is_normal() {
                state.open_journal(&context);
                state.journal_append(
                    JournalEvent::Mode {
                        mode: target.label().to_owned(),
                        settings: state.settings(),
                        judge_agent: state
                            .definition(target.label())
                            .and_then(|definition| definition.evidence)
                            .map(|spec| spec.judge_agent.to_owned()),
                    },
                    true,
                );
                state.journal_snapshot(true);
            } else if state.active_contract().is_some() {
                // An approved plan keeps a verification contract alive in
                // Normal mode. Keep the journal open so the verification /
                // gate-nudge events persist across interrupts and resume.
                state.journal_snapshot(true);
            } else {
                state.journal_snapshot(true);
                state.close_journal();
            }
        }
    }
    state.refresh_status();
    state.refresh_approval_status();
    state.notify(notice.unwrap_or(&switch_text));
}

/// The activation notice: the definition's own wording, or the baseline's.
pub(super) fn mode_switch_message(state: &ModeState, target: &ModeId) -> String {
    state
        .definition(target.label())
        .map(|definition| definition.switch_message.to_string())
        .unwrap_or_else(|| "Normal mode restored.".to_owned())
}

/// Add the active mode contract to this run's prompt. Prefer the shared
/// `systemPromptOptions.sections` object (the same seam the memory builtin
/// uses) so other handlers' prompt changes survive; fall back to appending to
/// the already-rendered prompt only for hosts without options.
pub(super) fn mode_prompt(
    event: PluginEvent<'_>,
    section: &str,
    prompt: &str,
) -> PluginEventOutcome {
    if let Some(options) = event
        .payload
        .get_mut("systemPromptOptions")
        .and_then(Value::as_object_mut)
    {
        let sections = options
            .entry("sections")
            .or_insert_with(|| Value::Object(Map::new()));
        if !sections.is_object() {
            *sections = Value::Object(Map::new());
        }
        if let Some(sections) = sections.as_object_mut() {
            sections.insert(section.to_owned(), Value::String(prompt.to_owned()));
            return PluginEventOutcome::None;
        }
    }

    let base = event
        .payload
        .get("systemPrompt")
        .and_then(Value::as_str)
        .unwrap_or_default();
    let prompt = if base.trim().is_empty() {
        prompt.to_owned()
    } else {
        format!("{base}\n\n{prompt}")
    };
    PluginEventOutcome::BeforeAgentStart {
        system_prompt: Some(prompt),
        message: None,
        messages: Vec::new(),
    }
}

/// Attach a one-shot mode-transition note to the turn's prompt outcome. The
/// note is a custom message, not a synthetic user prompt: it rides the
/// `before_agent_start` injection channel and cannot start a new run.
pub(super) fn with_transition(
    outcome: PluginEventOutcome,
    transition: Option<String>,
) -> PluginEventOutcome {
    let Some(text) = transition else {
        return outcome;
    };
    let message = serde_json::json!({
        "type": "custom_message",
        "customType": "mode_transition",
        "content": [{ "type": "text", "text": text }],
        // The UI already shows a mode notice; the model needs the text, the
        // transcript does not need another visible bubble on every resume.
        "display": false,
    });
    match outcome {
        PluginEventOutcome::BeforeAgentStart {
            system_prompt,
            messages,
            ..
        } => {
            let mut messages = messages;
            messages.push(message.clone());
            PluginEventOutcome::BeforeAgentStart {
                system_prompt,
                message: Some(message),
                messages,
            }
        }
        PluginEventOutcome::None => PluginEventOutcome::BeforeAgentStart {
            system_prompt: None,
            message: Some(message.clone()),
            messages: vec![message],
        },
        other => other,
    }
}
