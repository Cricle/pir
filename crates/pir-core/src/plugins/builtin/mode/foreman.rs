use super::*;

/// Delegation pure functions (approval ids/summaries, subagent-call scanning,
/// routing, child tool forcing) plus the per-session `Verification`
/// accessor: all owned by the engine-free crate so the plugin and the crate
/// cannot compute a different approval id or summary.
pub use pir_builtin_mode::{
    apply_foreman_routing, approval_block_reason, approval_id, approval_summary,
    fence_judge_subagent_tools, force_readonly_subagent_tools, force_reviewer_subagent_tools,
    plan_approval_block_reason, plan_approval_id, plan_summary, scan_subagent_calls,
    scan_subagent_calls_as, size_task, subagent_agents, truncate_chars, PromptShape, TaskInputs,
    TaskSize,
};

pub(super) async fn handle_foreman_command(state: &Arc<ModeState>, args: &str) -> CommandOutcome {
    let args = args.trim().to_ascii_lowercase();
    if args == "panel" {
        return open_foreman_panel(state).await;
    }
    // `/foreman` with no argument is the front door: in an interactive session
    // it opens the panel (workers, approvals, usage, last delivery); a
    // UI-less host still gets the text status below.
    if args.is_empty()
        && state
            .context()
            .and_then(|context| context.ui_arc())
            .is_some()
    {
        return open_foreman_panel(state).await;
    }
    if args == "report" {
        return CommandOutcome {
            ok: true,
            error: Some(match state.last_report() {
                Some(report) => report,
                None => "No delivery report yet. Delegate a task in foreman mode; the report \
                         appears when the run settles verified or unverified."
                    .to_owned(),
            }),
        };
    }
    if args.is_empty() || args == "status" {
        let settings = state.settings();
        let pending = state.pending_approvals().len();
        return CommandOutcome {
            ok: true,
            error: Some(format!(
                "Foreman settings: worktree={}, router={}, approvals={}; phase={}; \
                 pending approvals={pending}. Use `/foreman worktree on|off`, \
                 `/foreman router inline|process`, `/foreman approvals auto|manual`.",
                if settings.worktree { "on" } else { "off" },
                settings.router.label(),
                settings.approvals.label(),
                state.phase().label(),
            )),
        };
    }
    if let Some(context) = state.context() {
        if !context.is_active() {
            return command_error("Session changed; run /foreman again.");
        }
        if let Some(session) = context.session() {
            if !session.is_idle() {
                return command_error(BUSY_MESSAGE);
            }
        }
    }

    let mut settings = state.settings();
    let message: String;
    if let Some(rest) = args.strip_prefix("worktree ") {
        settings.worktree = match rest.trim() {
            "on" => {
                if let Some(context) = state.context() {
                    if let Some(cwd) = context.session().and_then(|session| session.cwd()) {
                        match git_repo_clean(cwd.as_ref()) {
                            Ok(true) => {}
                            Ok(false) => {
                                return command_error(
                                    "Worktree mode requires a clean git working tree.",
                                )
                            }
                            Err(error) => return command_error(&error),
                        }
                    }
                }
                true
            }
            "off" => false,
            _ => return command_error("Usage: /foreman worktree on|off"),
        };
        message = format!(
            "Foreman worktree: {}.",
            if settings.worktree { "on" } else { "off" }
        );
    } else if let Some(rest) = args.strip_prefix("router ") {
        settings.router = match RouterMode::parse(rest.trim()) {
            Some(router) => router,
            None => return command_error("Usage: /foreman router inline|process"),
        };
        message = format!("Foreman router: {}.", settings.router.label());
    } else if let Some(rest) = args.strip_prefix("approvals ") {
        settings.approvals = match ApprovalMode::parse(rest.trim()) {
            Some(approvals) => approvals,
            None => return command_error("Usage: /foreman approvals auto|manual"),
        };
        message = format!("Foreman approvals: {}.", settings.approvals.label());
    } else if args == "clean" {
        let cleaned = clean_retained_worktrees(state);
        return CommandOutcome {
            ok: true,
            error: Some(cleaned),
        };
    } else {
        return command_error(
            "Usage: /foreman [panel|status|report|clean] or /foreman worktree on|off, \
             /foreman router inline|process, /foreman approvals auto|manual",
        );
    }

    state.set_settings(settings);
    if let Some(context) = state.context() {
        if context.is_active() {
            persist_mode(&context, state.mode(), settings);
            state.open_journal(&context);
            state.journal_append(
                JournalEvent::Mode {
                    mode: state.mode().label().to_owned(),
                    settings,
                    judge_agent: state
                        .active_definition()
                        .and_then(|definition| definition.evidence)
                        .map(|spec| spec.judge_agent.to_owned()),
                },
                true,
            );
            state.journal_snapshot(true);
        }
    }
    state.refresh_status();
    state.notify(&message);
    CommandOutcome {
        ok: true,
        error: Some(message),
    }
}

pub(super) fn command_error(message: &str) -> CommandOutcome {
    CommandOutcome {
        ok: false,
        error: Some(message.to_owned()),
    }
}

pub(super) fn git_repo_clean(cwd: &Path) -> Result<bool, String> {
    let root = std::process::Command::new("git")
        .args(["-C"])
        .arg(cwd)
        .args(["rev-parse", "--show-toplevel"])
        .output()
        .map_err(|error| format!("Cannot run git: {error}"))?;
    if !root.status.success() {
        return Err("Worktree mode requires a git repository.".to_owned());
    }
    let status = std::process::Command::new("git")
        .args(["-C"])
        .arg(cwd)
        .args(["status", "--porcelain"])
        .output()
        .map_err(|error| format!("Cannot run git status: {error}"))?;
    if !status.status.success() {
        return Err("Cannot inspect the git working tree.".to_owned());
    }
    Ok(status.stdout.is_empty())
}

pub(super) fn clean_retained_worktrees(state: &ModeState) -> String {
    let Some(context) = state.context() else {
        return "No active session; nothing to clean.".to_owned();
    };
    let Some(session) = context.session() else {
        return "No active session; nothing to clean.".to_owned();
    };
    let Some(path) = session_file_of(session) else {
        return "This session has no file-backed foreman worktrees.".to_owned();
    };
    let mut removed = 0usize;
    let mut failed = 0usize;
    if let Ok(text) = std::fs::read_to_string(path.as_ref()) {
        for line in text.lines() {
            let Ok(entry) = serde_json::from_str::<Value>(line) else {
                continue;
            };
            let Some(results) = entry
                .pointer("/message/details/results")
                .and_then(Value::as_array)
            else {
                continue;
            };
            for result in results {
                let Some(worktree) = result.get("worktree") else {
                    continue;
                };
                // `cleaned` means the worktree is already gone. A merged
                // worktree whose cleanup failed is still retained.
                if worktree.get("cleaned").and_then(Value::as_bool) == Some(true) {
                    continue;
                }
                let (Some(repo), Some(worktree_path)) = (
                    worktree.get("repo").and_then(Value::as_str),
                    worktree.get("path").and_then(Value::as_str),
                ) else {
                    continue;
                };
                let removed_ok = std::process::Command::new("git")
                    .args(["-C", repo, "worktree", "remove", "--force", worktree_path])
                    .status();
                if removed_ok.is_ok_and(|status| status.success()) {
                    removed += 1;
                } else {
                    failed += 1;
                }
                if let Some(branch) = worktree.get("branch").and_then(Value::as_str) {
                    let _ = std::process::Command::new("git")
                        .args(["-C", repo, "branch", "-D", branch])
                        .status();
                }
            }
        }
    }
    format!("Cleaned {removed} retained worktree(s); {failed} failed.")
}

pub(super) async fn run_approval_ui(
    state: &Arc<ModeState>,
    ui: Arc<dyn crate::plugins::services::UiService>,
    messages: Option<Arc<dyn crate::plugins::services::MessageService>>,
) -> String {
    // The key-driven panel is the native surface: `a`/`d`/`r` match the mode
    // and plan panels, and `w` matches the plan panel's approve+delegate.
    // A host that does not implement `ctx.ui.custom` (a bridge, a scripted
    // shell) falls through to the selector menu below, which every host with
    // a `select` can render and which stays the one-shot path for scripts.
    match super::approvals_panel::open_approvals_panel(state, Arc::clone(&ui)).await {
        Ok(Some(action)) => {
            return super::approvals_panel::apply_panel_action(state, ui, messages, action).await;
        }
        Ok(None) => return "Approval cancelled.".to_owned(),
        // No `custom` on this host: the selector below is the fallback. A
        // panel that failed for any other reason must not silently become a
        // second dialog; report it instead.
        Err(crate::plugins::services::PluginServiceError::Unavailable { .. }) => {}
        Err(error) => {
            return format!(
                "The approval panel could not be shown: {error}. Use `/approvals --json` or \
                 `pir foreman approve <id>`."
            );
        }
    }
    loop {
        // A request past its 24h window must not be offered as decidable:
        // expire before listing, the same rule the CLI status/decide path
        // applies.
        state.expire_stale_approvals();
        let pending = state.pending_approvals();
        if pending.is_empty() {
            return "No pending approvals.".to_owned();
        }
        let has_plan = pending
            .iter()
            .any(|approval| approval.kind == ApprovalKind::Plan);
        // A worker approval starts work in the user's filesystem: name the
        // directory it will run in. The picker is one line, so keep the tail
        // (the leaf directory is the identifying part of a long path).
        let worker_cwd = state
            .context()
            .and_then(|context| context.session_arc())
            .and_then(|session| session.cwd())
            .map(|cwd| {
                let text = cwd.to_string_lossy();
                let tail = text.rsplit(['/', '\\']).next().unwrap_or(&text);
                if tail.is_empty() {
                    text.into_owned()
                } else {
                    format!("…{}{}", std::path::MAIN_SEPARATOR, tail)
                }
            });
        let mut options: Vec<SelectOption> = Vec::with_capacity(pending.len() * 4 + 2);
        // Cancel is FIRST, not last. The old order put `Approve worker #…`
        // under the initial cursor, so a user who opened `/approvals` to look
        // and pressed Enter approved a delegation by accident — the one
        // irreversible default in the whole surface. Enter now cancels.
        options.push(SelectOption::new("Cancel (Esc)", "cancel"));
        for approval in &pending {
            let label = if approval.kind == ApprovalKind::Plan {
                "plan"
            } else {
                "worker"
            };
            let mut detail = approval_dialog_detail(approval);
            if approval.kind == ApprovalKind::Worker {
                if let Some(cwd) = worker_cwd.as_deref() {
                    detail.push_str(" · cwd=");
                    detail.push_str(cwd);
                }
            }
            options.push(SelectOption::new(
                format!("Approve {label} #{} — {detail}", approval.id),
                format!("approve:{}", approval.id),
            ));
            if approval.kind == ApprovalKind::Plan {
                // `w` in the plan panel, as a menu entry: install the
                // contract and switch to foreman so the plan's tasks go to
                // workers under the reviewer gate.
                options.push(SelectOption::new(
                    format!(
                        "Approve plan #{} & delegate to workers… — {detail}",
                        approval.id
                    ),
                    format!("delegate:{}", approval.id),
                ));
                // A denial without a reason teaches the model nothing, and the
                // plan loop's next revision is exactly where the user's
                // objection belongs. This entry opens the editor first and
                // denies with the text.
                options.push(SelectOption::new(
                    format!("Deny plan #{} with feedback… — {detail}", approval.id),
                    format!("deny_feedback:{}", approval.id),
                ));
                options.push(SelectOption::new(
                    format!("Deny plan #{} — {detail}", approval.id),
                    format!("deny:{}", approval.id),
                ));
                // The plan text is far too long for a one-line picker; offer an
                // explicit read-only view (Esc returns to this menu). It stays
                // below the decisions, and Cancel leads the whole list.
                // The title says read-only because the editor below returns an
                // edited copy that is deliberately discarded.
                options.push(SelectOption::new(
                    format!(
                        "Review plan #{} — {detail} (read-only; edits are not saved)",
                        approval.id
                    ),
                    format!("review:{}", approval.id),
                ));
            } else {
                // A worker denial with feedback steers the foreman to a
                // different approach instead of retrying the rejected one —
                // the same affordance the panel's `r` key offers.
                options.push(SelectOption::new(
                    format!("Deny worker #{} with feedback… — {detail}", approval.id),
                    format!("deny_feedback:{}", approval.id),
                ));
                options.push(SelectOption::new(
                    format!("Deny {label} #{} — {detail}", approval.id),
                    format!("deny:{}", approval.id),
                ));
            }
        }
        if pending.len() > 1 {
            options.push(SelectOption::new("Approve all", "approve_all"));
        }
        let Some(choice) = ui
            .select(
                if has_plan {
                    "Plan & approvals"
                } else {
                    "Foreman approvals"
                },
                &options,
                DialogOptions::default(),
            )
            .await
            .ok()
            .flatten()
        else {
            return "Approval cancelled.".to_owned();
        };
        if choice == "cancel" {
            return "Approval cancelled.".to_owned();
        }
        if let Some(id) = choice.strip_prefix("review:") {
            if let Some(record) = pending.iter().find(|record| record.id == id) {
                // The review text is shared with the key panel's detail
                // section (one builder, so both surfaces describe one id the
                // same way). Display-only: the editor returns an edited copy,
                // but the approved plan is the one recorded at submission.
                // Esc closes and the menu reopens.
                let text = plan_review_text(state, record);
                let _ = ui
                    .editor(
                        &format!("Plan {}", record.id),
                        Some(&text),
                        DialogOptions::default(),
                    )
                    .await;
            }
            continue;
        }
        if let Some(id) = choice.strip_prefix("delegate:") {
            // Same wording rule as the key panel: only promise a foreman
            // switch when the host actually defines that mode.
            let delegating = state.knows_mode("foreman");
            if let Some(record) = state.decide_approval(id, true) {
                apply_decision(state, messages.as_deref(), &record, true, None, true);
                return if delegating {
                    format!(
                        "Approved plan {}; switching to foreman to delegate its tasks.",
                        record.id
                    )
                } else {
                    format!(
                        "Approved plan {}; no foreman mode is installed, so the contract \
                         executes in this session.",
                        record.id
                    )
                };
            }
            return format!("Plan approval {id} is no longer pending.");
        }
        if choice == "approve_all" {
            let mut count = 0usize;
            let mut approved_plan = false;
            for approval in pending {
                if let Some(record) = state.decide_approval(&approval.id, true) {
                    approved_plan |= record.kind == ApprovalKind::Plan;
                    apply_decision(state, messages.as_deref(), &record, true, None, false);
                    count += 1;
                }
            }
            return if approved_plan {
                format!(
                    "Approved {count} request(s); executing the plan under its verification contract."
                )
            } else {
                format!("Approved {count} request(s).")
            };
        }
        let Some((decision, id)) = choice.split_once(':') else {
            return "Approval cancelled.".to_owned();
        };
        if !matches!(decision, "approve" | "deny" | "deny_feedback") {
            return "Approval cancelled.".to_owned();
        }
        return super::approvals_panel::decide_with_feedback(
            state,
            &ui,
            messages.as_deref(),
            decision,
            id,
        )
        .await;
    }
}

pub(super) const EXECUTION_CONTRACT_SECTION: &str = "execution_contract";
/// Per-run system-prompt excerpt cap. The full plan stays in the one-time
/// approval follow-up and the journal; repeating it on every turn was pure
/// context cost (and cache_read kept paying for it).
pub(super) const MAX_CONTRACT_PLAN_PROMPT_CHARS: usize = 2000;

/// Append the approved checklist to an execution prompt, in the exact ordinals
/// `plan_step` accepts.
///
/// Only open steps are listed: a resumed run after a crash should not re-read
/// work it already reported done, and "all steps done" is itself useful signal
/// for the final verification. An empty checklist prints nothing — a contract
/// from before `tasks` existed must not grow a fake section.
pub(super) fn append_contract_tasks(prompt: &mut String, tasks: &[pir_builtin_mode::PlanTask]) {
    use pir_builtin_mode::PlanTaskStatus;
    if tasks.is_empty() {
        return;
    }
    let done = tasks
        .iter()
        .filter(|task| task.status == PlanTaskStatus::Done)
        .count();
    prompt.push_str(&format!(
        "\n\nPlan checklist ({done}/{} done). Call `plan_step` with these exact ids:\n",
        tasks.len()
    ));
    for task in tasks {
        let mark = match task.status {
            PlanTaskStatus::Done => '✓',
            PlanTaskStatus::InProgress => '◐',
            PlanTaskStatus::Pending => '○',
        };
        prompt.push_str(&format!("  {mark} {} {}\n", task.id, task.subject));
    }
}
pub(super) const EXECUTION_CONTRACT_PROMPT_HEAD: &str = r#"<execution_contract>
An approved plan is active for this run. It is the only active plan: ignore
any earlier plan text in this conversation that conflicts with it. Keep it as
the acceptance contract:
"#;
pub(super) const EXECUTION_CONTRACT_PROMPT_TAIL: &str = r#"
The plan's ordered steps live in `<session>.plan.json`; call `plan_step` with
the step ordinal when you start and finish each one, so the checklist and the
status band track the real work instead of the submission snapshot.
Before reporting done you MUST actually run a verification command with the
available tools and observe a successful result. Saying "verified" or reasoning
about correctness is not verification: a real tool result with a zero exit
status is required. If verification fails, fix the cause and run it again.
</execution_contract>"#;

/// Head of the declared-check prompt. This is the plan-free variant of the
/// execution contract: there is no approved plan to restate, only a check the
/// user declared up front, so the prompt says that and nothing more. Without
/// this arm a `--check` contract would gate every settle while never telling
/// the model the exact string it must run.
pub(super) const DECLARED_CHECK_PROMPT_HEAD: &str = r#"<declared_verification>
This session declares a verification check. The run is not complete until one
of the commands below has actually been executed and succeeded.
"#;
pub(super) const DECLARED_CHECK_PROMPT_TAIL: &str = r#"
A tool result with a zero exit status is required. Saying "verified" or
reasoning about correctness does not count. If the check fails, fix the cause
and run the exact command again.

NEVER create, generate or edit a file, directory or environment variable for
the purpose of making this check pass. If the command cannot succeed on the
work you were asked to do, say so and stop: a check that only passes because
you manufactured its input is worse than an unverified run, and it will be
reported as such.
</declared_verification>"#;

/// The one transcript shape both hosts publish, with the older wrapped views
/// still accepted.
///
/// `SessionContextSnapshot.entries` is the FLAT message array
/// `serialize_projection_snapshot` builds (`Vec<Message>` -> JSON) for both the
/// interactive host and `pir print`. An earlier reader here assumed each
/// element was a view object (`{"messages":[...]}` or
/// `{"entry":{"message":...}}`) — the shape of the JS `getSessionManagerJson`
/// projection, which is not what `SessionService::entries()` returns. On a real
/// run that made every lookup scan a flat array for keys that never exist, so
/// `shell_call_baseline` returned `Some([])` where the truth was "the
/// transcript already contains these calls" — a fail-open that let a previous
/// prompt's successful `--check` satisfy the next task's freshly armed
/// contract (PIR-BIN-124). Accepting a bare message element first fixes the
/// real wire; the wrapped forms stay for hosts that publish per-entry views.
pub(super) fn for_each_transcript_message(entries: &Value, mut visit: impl FnMut(&Value)) {
    let Some(items) = entries.as_array() else {
        return;
    };
    for item in items {
        if item.get("role").is_some() {
            visit(item);
            continue;
        }
        if let Some(messages) = item.get("messages").and_then(Value::as_array) {
            for message in messages {
                visit(message);
            }
            continue;
        }
        if let Some(message) = item.get("entry").and_then(|entry| entry.get("message")) {
            visit(message);
        }
    }
}

/// Hashes of shell tool calls already present in the session transcript. Used
/// as the evidence baseline when a plan is approved, so investigation-time
/// commands can never satisfy the execution contract even if the approval
/// message later disappears from the compacted context.
///
/// `None` means "this host cannot tell me", which fails the gate closed. A
/// host that HAS a session identity but cannot enumerate its entries is that
/// same case, so the whole chain is `?`: an unknown transcript must not be
/// read as "nothing happened before" (`an_unknown_transcript_fails_closed`).
/// A session that reports an empty projection is different — it enumerates
/// successfully and the baseline is the empty set.
///
/// `pir print` used to hit the `None` branch on every run because it never
/// bound `SessionService`; it now binds `PrintSessionService`, which keeps the
/// entries from each snapshot push and answers this call.
pub(super) fn shell_call_baseline(context: &PluginContext) -> Option<Vec<u64>> {
    let session = context.session()?;
    let entries = session.entries()?;
    // `entries.as_array()?` used to be the gate: a host that answers with a
    // non-array is "cannot tell me", which still fails closed. An empty array
    // is a complete answer (no history) and yields an empty baseline.
    entries.as_array()?;
    let mut hashes = Vec::new();
    for_each_transcript_message(&entries, |message| {
        pir_builtin_mode::collect_shell_call_hashes(message, &mut hashes);
    });
    hashes.sort_unstable();
    hashes.dedup();
    Some(hashes)
}

/// Apply an approval decision's side effects: send the follow-up message and,
/// for an approved plan, switch the session to normal mode so the follow-up
/// executes with the full tool surface. A denied plan stays in plan mode with
/// the submitted plan retained for revision.
pub(super) fn apply_decision(
    state: &Arc<ModeState>,
    messages: Option<&dyn crate::plugins::services::MessageService>,
    record: &ApprovalRecord,
    approved: bool,
    feedback: Option<&str>,
    delegate: bool,
) {
    // `w` only means "delegate" when this host has the foreman mode; without
    // it the approval still executes locally rather than promising a worker
    // run the host cannot perform.
    let delegate = delegate && state.knows_mode("foreman");
    if record.kind == ApprovalKind::Plan {
        if approved {
            // Install the contract in memory BEFORE the mode switch: apply_mode
            // snapshots the journal, so the contract is persisted with the
            // switch and survives resume.
            if let Some(plan) = record.plan.as_deref() {
                state.set_active_contract(journal::ExecutionContract {
                    plan: plan.to_owned(),
                    verification: record.verification.clone(),
                    approval_id: Some(record.id.clone()),
                    evidence_baseline: state.context().as_ref().and_then(shell_call_baseline),
                    tasks: record.tasks.clone(),
                });
            }
            // Persist + announce the mode switch before the follow-up message
            // is pumped, so the execution run starts with the right tool
            // surface. Bypass the busy guard (the submit-plan run is still
            // active here). `w` (approve & delegate) targets foreman so the
            // plan's tasks are handed to workers; plain `a` implements them
            // in this session.
            let target = if delegate && state.knows_mode("foreman") {
                ModeId::new("foreman")
            } else {
                ModeId::normal()
            };
            if state
                .active_definition()
                .is_some_and(|definition| definition.accepts_plans)
            {
                let notice = if target.is_normal() {
                    "Plan approved. Leaving plan mode; the verification contract is active."
                } else {
                    "Plan approved. Entering foreman mode: delegate the plan's tasks to workers, \
                     then obtain a reviewer PASS."
                };
                apply_mode_with_notice(state, target, Some(notice));
            }
        } else {
            state.revise_plan();
        }
    }
    if let Some(messages) = messages {
        send_approval_message(messages, record, approved, feedback, delegate);
    }
}

pub(super) fn approval_dialog_detail(approval: &ApprovalRecord) -> String {
    // The plan dialog is a single-line picker; show the summary, the step
    // count and the first verification command (the contract being approved)
    // instead of a bare title.
    let mut detail = approval.summary.clone();
    if !approval.tasks.is_empty() {
        detail.push_str(&format!(" · {} steps", approval.tasks.len()));
    }
    if let Some(verification) = approval.verification.as_ref() {
        let commands = verification.commands();
        if !commands.is_empty() {
            detail.push_str(" · verify: ");
            detail.push_str(&crate::text::truncate_chars_with_marker(&commands[0], 100));
            if commands.len() > 1 {
                detail.push_str(&format!(" (+{})", commands.len() - 1));
            }
        }
    }
    detail
}

/// The read-only review text for one plan approval: the submitted plan, its
/// steps, the acceptance commands, and — when the sidecar still describes
/// this submission — the approach/files/diff preview.
///
/// One builder shared by the selector's `Review plan` entry and the key
/// panel's detail section, so the two surfaces cannot describe one id
/// differently.
pub(super) fn plan_review_text(state: &Arc<ModeState>, record: &ApprovalRecord) -> String {
    let sidecar = state
        .plan_file_path()
        .and_then(|path| state.read_plan_file_cached(&path).ok().flatten());
    super::approvals_panel::plan_review_text(record, sidecar.as_ref())
}

pub(super) fn send_approval_message(
    messages: &dyn crate::plugins::services::MessageService,
    record: &ApprovalRecord,
    approved: bool,
    feedback: Option<&str>,
    delegate: bool,
) {
    let content = if record.kind == ApprovalKind::Plan {
        if approved {
            let plan = record.plan.as_deref().unwrap_or("(see submitted plan)");
            let instruction = if delegate {
                "Execute this plan NOW in foreman mode: delegate each task through the \
                 `subagent` tool, then obtain an independent reviewer PASS before finishing."
            } else {
                "Implement this plan now. Use the appropriate tools and verify the result \
                 before reporting done."
            };
            let mut content = format!(
                "PLAN APPROVED: the user approved your plan `{}`.\n\n{}\n\n{instruction}",
                record.id, plan
            );
            // The checklist is the authoritative step list; the prose above is
            // free-form and may not be numbered at all. Hand the model the same
            // ordinals the panel shows and `plan_step` accepts.
            append_contract_tasks(&mut content, &record.tasks);
            if let Some(verification) = record.verification.as_ref() {
                let text = verification.display();
                if !text.trim().is_empty() {
                    content.push_str(
                        "\n\nExecution verification criteria (a real tool result must show success):\n",
                    );
                    content.push_str("Run one of these commands EXACTLY:\n");
                    content.push_str(text.trim());
                }
            }
            content
        } else {
            let mut content = format!(
                "PLAN DENIED: the user did not approve plan `{}`. Revise it and call submit_plan \
                 again.",
                record.id
            );
            if let Some(feedback) = feedback.map(str::trim).filter(|text| !text.is_empty()) {
                content.push_str("\n\nUser feedback:\n");
                content.push_str(feedback);
            } else {
                content.push_str(
                    "\n\nNo feedback was provided; look for a clarifying question from the user \
                     in their next message.",
                );
            }
            content
        }
    } else if approved {
        format!(
            "FOREMAN APPROVAL APPROVED: `{}` ({}). Retry that worker delegation now, then \
             run the independent reviewer before finishing.",
            record.id, record.summary
        )
    } else {
        let mut content = format!(
            "FOREMAN APPROVAL DENIED: `{}` ({}). Do not retry this delegation; choose a \
             different approach or report the blocker to the user.",
            record.id, record.summary
        );
        if let Some(feedback) = feedback.map(str::trim).filter(|text| !text.is_empty()) {
            content.push_str("\n\nUser feedback:\n");
            content.push_str(feedback);
        }
        content
    };
    messages.send_user_message(
        UserContent::Text(content),
        SendUserMessageOptions {
            deliver_as: Some(DeliverAs::FollowUp),
        },
    );
}
