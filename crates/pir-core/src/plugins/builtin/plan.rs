//! `builtin:plan` — the investigation mode, as a plugin-defined mode.
//!
//! This plugin exists to prove the seam: it registers a [`ModeDefinition`] and
//! a tool, and the engine's mode host resolves both without knowing the label
//! `plan`. Nothing here is special-cased in `builtin:mode`; foreman is a
//! sibling plugin built exactly the same way.
//!
//! What the mode asks of the session:
//! - **read-only**: direct mutations are blocked and hidden, and subagent
//!   children are fenced to inspection tools, so the investigation cannot
//!   accidentally change the workspace it is reasoning about;
//! - **one exit surface**: [`SubmitPlanTool`] carries the plan and the
//!   acceptance commands. The mode host intercepts that call and turns it into
//!   an approval, which is how the run leaves plan mode with a contract.
//!
//! The plan is written to `<session>.plan.json` next to the transcript, with
//! an ordered check-list, so the agreed plan outlives the conversation that
//! produced it — the reason a long task no longer "forgets" what it decided to
//! do after a compaction or a resume.

use std::sync::atomic::AtomicBool;
use std::sync::Arc;

use serde_json::Value as JsonValue;

use crate::extensions::CommandOutcome;
use crate::plugins::context::PluginContext;
use crate::plugins::mode_registry::ModeDefinition;
use crate::plugins::plugin::AgentPlugin;
use crate::plugins::services::{
    DialogOptions, EventService, FactoryRenderContext, OverlayComponent, OverlayComponentFactory,
    OverlayDone, UiService,
};
use crate::plugins::source::PluginInfo;
use crate::plugins::{CommandBackend, CommandHandler, RegistrationContext};
use pir_builtin_mode::ApprovalKind;
use pir_plugin_api::builtin_names;

pub mod plan_step;
pub mod submit_plan;

/// `builtin:plan` name (the `builtin:` prefix is added by [`PluginInfo`]).
pub const PLUGIN_NAME: &str = builtin_names::PLAN;
/// The slash command that inspects and manages the plan of record.
pub const COMMAND_NAME: &str = "plan";
/// The chord that opens the plan panel. Free at the time of writing;
/// `ctrl+shift+m` (mode panel), `ctrl+shift+t` (todo) and `ctrl+shift+a`
/// (subagents) are taken.
pub const PANEL_SHORTCUT: &str = "ctrl+shift+n";
/// Toggle plan mode from anywhere: entering from any other mode, leaving when
/// already in it. `alt+m` is free in the default table (the alt chords already
/// in use are up/down, v, b, f, d, y, z, q, p) and is reachable with one hand,
/// which a three-modifier chord is not.
pub const TOGGLE_SHORTCUT: &str = "alt+m";
/// Bus channel a panel/command decision is delivered on.
///
/// The approval queue lives inside `builtin:mode`; the plan panel is this
/// plugin's. A one-message event keeps the decision semantics owned by the
/// mode host (`decide_approval` + `apply_decision`) instead of reimplementing
/// them here. Payload: `{id, approved, feedback?}`.
pub const PLAN_DECISION_CHANNEL: &str = "plan_decision";
/// Bus channel a step update is announced on, so the mode host can refresh the
/// band's `x/y steps` cells without polling the sidecar.
pub const PLAN_PROGRESS_CHANNEL: &str = "plan_progress";
/// Bus channel the one-key toggle is delivered on.
///
/// The mode state belongs to `builtin:mode`; this plugin only knows the user
/// pressed the toggle. Payload: `{}` — the mode host decides enter vs leave
/// from its own current mode.
pub const PLAN_TOGGLE_CHANNEL: &str = "plan_toggle";
/// Bus channel asking the plan panel to open, so a submitted plan is
/// reviewed immediately instead of waiting for `ctrl+shift+n`.
///
/// Payload: `{id, source}`. The mode host emits this right after a new plan
/// approval is created; this plugin owns the panel and opens it (no-op
/// without a UI or a transcript). Subscribers ignore ids they already show.
pub const PLAN_PANEL_OPEN_CHANNEL: &str = "plan_panel_open";
/// Bus channel an abandoned execution contract is cancelled on.
///
/// The contract lives in the mode host; abandoning it is that host's state
/// change (it clears `active_contract`, journals `ContractCancelled`, and
/// drops the phase). Payload: `{id, reason?}`. The plan plugin only knows the
/// user asked; a host with no subscriber leaves the contract in place and the
/// caller reports the failure.
pub const PLAN_CANCEL_CHANNEL: &str = "plan_cancel";
/// Prompt section this mode writes its contract into.
pub const PLAN_SECTION: &str = "plan_mode";

/// The plan contract injected into the system prompt while this mode is active.
///
/// Static on purpose: user input never becomes part of the system prompt
/// through this plugin.
pub const PLAN_PROMPT: &str = r#"<plan_mode>
You are in PLAN mode. The user explicitly enabled this mode.

Your job is to investigate and produce a concrete plan:
- Start with a short brainstorm: state the goal and constraints, propose 2-3
  concrete approaches with their trade-offs, and ask the user to choose when
  the choice changes the plan. Do not silently pick one.
- Do not edit files, run mutating shell commands, or otherwise change the
  workspace. Those tools are hidden and blocked in this mode.
- Your model-facing tool surface is restricted to read-only tools and
  `subagent`; only read-only subagents (`scout`, `planner`, `reviewer`) are
  allowed. Never try to call an unlisted tool.
- Inspect the relevant files and repository state. You may delegate read-only
  investigation to scout/planner subagents.
- Produce a concrete plan: steps in order, files to change, risks, and how to
  verify the result. Do not execute the plan.
- Each step must be a deliverable-sized unit a human can accept on its own,
  not an investigation step ("read X", "decide Y") and not a bundle of several
  unrelated changes. Order them in execution order.
- When the plan is ready, call the `submit_plan` tool with the full plan text.
  `tasks` is REQUIRED: one short imperative subject per step, at least one
  entry, no duplicate subjects; give each step its own `acceptance` check when
  it has one, so the reviewer can confirm that step rather than only the
  whole plan. Also pass `approach` (the chosen approach and the alternatives
  it beat), `files` (`{path, change}` per file), and an optional `diff`
  preview when you have one; the approver sees them, and none of it is applied
  automatically. `verification` is REQUIRED and must be a
  non-empty array of exact shell commands runnable in this workspace (for
  example ["cargo test"]); prose is rejected because it cannot be checked. The
  approved plan completes only when one of those commands runs and succeeds.
  For a deliverable that can run (a program, script, or page), at least one
  command must execute the delivered artifact's startup and first execution
  cycle; a parser, grep, or source inspection alone is not enough.
  If no safe runtime command exists, say so in the plan and name the closest
  executable check. That sends it to the user for approval. If the user approves,
  the session switches to normal mode (or foreman mode when they choose
  approve & delegate) and a follow-up message asks you to implement or delegate
  the approved plan. If the user denies or asks for changes, revise
  the plan and submit it again. Do not try to execute the plan before it is
  approved.
- After the plan is approved and you are implementing it, call `plan_step`
  with the ordinal of each step as you start and finish it, so the user's band
  and panel show real progress. This tool only exists under an approved plan.
- Ask for clarification only if a missing decision blocks a correct plan.
- NEVER sleep, poll, or spin while investigation or approval is pending.
  Subagent results and plan decisions arrive as messages after you END your
  turn; after `submit_plan`, stop immediately and wait for the decision
  follow-up instead of doing more work or calling sleep/wait tools.
- Stay in plan mode until your plan is approved (which switches to normal), or
  until the user runs `/mode normal` or `/mode foreman`.
</plan_mode>"#;

/// Tell the model the plan's steps are a check-list it must fill in: without
/// this the plan is prose and the panel has nothing to tick off.
const PLAN_TASKS_NOTE: &str = r#"

The `submit_plan` call also takes `tasks`: the same ordered steps as short
`subject` strings. They become the plan's check-list, tracked next to the
session in <session>.plan.json, so a long or resumed run can see which steps
are still open. Write one task per step, in the order you intend to do them.
The subjects are also what `plan_step` updates by ordinal, so keep each one
distinct and short enough to read as a checklist row."#;

/// The plan mode's definition: what the engine needs to run this mode.
pub fn plan_definition() -> ModeDefinition {
    ModeDefinition::new(
        PLUGIN_NAME,
        PLAN_SECTION,
        // The prompt has no settings-dependent half: plan mode routes nothing.
        |_| format!("{PLAN_PROMPT}{PLAN_TASKS_NOTE}"),
    )
    .read_only(pir_builtin_mode::PLAN_ALLOWED_TOOLS)
    .read_only_children()
    .accepts_plans()
    .initial_phase(pir_builtin_mode::Phase::Planning)
    .switch_message(
        "Plan mode enabled. Direct mutations are blocked; investigate and submit a plan.",
    )
}

/// `builtin:plan`.
pub struct PlanPlugin {
    info: PluginInfo,
    /// The session context this plugin was bound to, used by `/plan` and the
    /// panel to find the transcript (and therefore the plan sidecar).
    ///
    /// Stored rather than passed because a `register()` pass runs before any
    /// binding, and a command handler has no `&self` at call time.
    context: std::sync::RwLock<Option<PluginContext>>,
    /// A handle to this plugin for the `/plan` handler.
    ///
    /// `register()` is called on the trait object, so the handler cannot
    /// capture `self`. The host's factory uses [`Self::new_shared`]; a test
    /// that builds the plugin directly leaves this empty and `/plan` reports
    /// "no session handle" instead of panicking.
    weak_self: std::sync::Weak<PlanPlugin>,
    /// Subscription to [`PLAN_PANEL_OPEN_CHANNEL`] (set on context bind).
    panel_open_bus: std::sync::Mutex<Option<crate::plugins::services::Subscription>>,
    /// Approval id whose panel an auto-open request already spawned; cleared
    /// when that panel closes so a later submission can open again.
    panel_open_id: Arc<std::sync::Mutex<Option<String>>>,
}

impl PlanPlugin {
    /// A standalone instance (tests, protocol shells). `/plan` cannot resolve a
    /// session through it; use [`Self::new_shared`] for a live host.
    pub fn new() -> Self {
        let info = super::builtin_plugin_info(PLUGIN_NAME);
        Self {
            info,
            context: std::sync::RwLock::new(None),
            weak_self: std::sync::Weak::new(),
            panel_open_bus: std::sync::Mutex::new(None),
            panel_open_id: Arc::new(std::sync::Mutex::new(None)),
        }
    }

    /// The factory form: the plugin can hand its own handler an `Arc` to
    /// itself, which is how `/plan` reaches the bound session.
    pub fn new_shared() -> Arc<Self> {
        let info = super::builtin_plugin_info(PLUGIN_NAME);
        Arc::new_cyclic(|weak_self| Self {
            info,
            context: std::sync::RwLock::new(None),
            weak_self: weak_self.clone(),
            panel_open_bus: std::sync::Mutex::new(None),
            panel_open_id: Arc::new(std::sync::Mutex::new(None)),
        })
    }

    fn arc(&self) -> Option<Arc<Self>> {
        self.weak_self.upgrade()
    }

    /// The bound context, if the host has rebound since this plugin loaded.
    fn context(&self) -> Option<PluginContext> {
        self.context
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
            .filter(|context| context.is_active())
    }

    /// The plan sidecar for the bound session, or `None` without a transcript.
    fn plan_path(&self) -> Result<std::path::PathBuf, String> {
        let context = self
            .context()
            .ok_or_else(|| "No active session; the plan of record is per session.".to_owned())?;
        let path = context
            .session()
            .and_then(crate::plugins::builtin::mode::session_file_of)
            .ok_or_else(|| {
                "This session has no transcript file, so it has no plan sidecar.".to_owned()
            })?;
        Ok(pir_builtin_mode::plan_path(path.as_ref()))
    }

    /// Publish a plan decision for `builtin:mode` to apply.
    ///
    /// One message keeps the semantics in the mode host: `decide_approval`
    /// journals the decision and `apply_decision` installs the contract,
    /// switches back to normal, and sends the follow-up. This plugin only
    /// knows that a plan decision was made.
    ///
    /// Returns whether a decision was delivered. A host without the event bus
    /// or without `builtin:mode` cannot act on it, and the caller must say so
    /// instead of reporting a successful approval that never happened.
    fn emit_decision(&self, id: &str, approved: bool, feedback: Option<&str>) -> bool {
        let Some(context) = self.context() else {
            return false;
        };
        let Some(events) = context.events_arc() else {
            return false;
        };
        events.emit(
            PLAN_DECISION_CHANNEL,
            serde_json::json!({
                "id": id,
                "approved": approved,
                "feedback": feedback,
            }),
        );
        true
    }

    /// Ask the mode host to abandon the approved plan's execution contract.
    ///
    /// `true` means the bus delivered the request; the mode host applies it
    /// (clearing the contract and journaling `ContractCancelled`). A host with
    /// no `builtin:mode` subscriber leaves the contract in place — the caller
    /// must report the failure instead of claiming the plan was abandoned.
    fn cancel_contract(&self, id: &str) -> bool {
        let Some(context) = self.context() else {
            return false;
        };
        let Some(events) = context.events_arc() else {
            return false;
        };
        events.emit(
            PLAN_CANCEL_CHANNEL,
            serde_json::json!({
                "id": id,
                "reason": "cleared with /plan clear --force",
            }),
        );
        true
    }
}

impl PlanPlugin {
    /// Listen for [`PLAN_PANEL_OPEN_CHANNEL`] and open the plan panel for a
    /// newly submitted plan. A rebind must replace the previous session's
    /// callback, or a stale weak/context would open panels twice.
    fn subscribe_panel_open(&self, ctx: &PluginContext) {
        let Some(events) = ctx.events_arc() else {
            return;
        };
        if let Some(old) = self
            .panel_open_bus
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .take()
        {
            old.cancel();
        }
        let weak = self.weak_self.clone();
        let opened = Arc::clone(&self.panel_open_id);
        let subscription = events.subscribe(
            PLAN_PANEL_OPEN_CHANNEL,
            Arc::new(move |data| {
                let Some(id) = data.get("id").and_then(JsonValue::as_str) else {
                    return;
                };
                if data.get("source").and_then(JsonValue::as_str) != Some("submit_plan") {
                    return;
                }
                let Some(plugin) = weak.upgrade() else {
                    return;
                };
                // A host without a UI or without the mode plugin has nothing
                // to show: the notification's chord path still works later.
                let Some(context) = plugin.context() else {
                    return;
                };
                if context.ui_arc().is_none() {
                    return;
                }
                {
                    let mut slot = opened
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner);
                    if slot.as_deref() == Some(id) {
                        return;
                    }
                    *slot = Some(id.to_owned());
                }
                let Ok(handle) = tokio::runtime::Handle::try_current() else {
                    *opened
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner) = None;
                    return;
                };
                let id = id.to_owned();
                let opened = Arc::clone(&opened);
                handle.spawn(async move {
                    // `ui.custom` resolves only when the panel closes, so it
                    // cannot run inline in the synchronous bus callback.
                    let result = open_plan_panel(&plugin).await;
                    {
                        let mut slot = opened
                            .lock()
                            .unwrap_or_else(std::sync::PoisonError::into_inner);
                        if slot.as_deref() == Some(id.as_str()) {
                            *slot = None;
                        }
                    }
                    if let Err(error) = result {
                        tracing::debug!(%error, "plan panel auto-open failed");
                    }
                });
            }),
        );
        *self
            .panel_open_bus
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(subscription);
    }
}

impl Default for PlanPlugin {
    fn default() -> Self {
        Self::new()
    }
}

impl AgentPlugin for PlanPlugin {
    fn info(&self) -> &PluginInfo {
        &self.info
    }

    fn register(&self, ctx: &mut RegistrationContext<'_>) -> anyhow::Result<()> {
        // The definition is what makes this a mode; the tools are its exit and
        // its progress channel.
        ctx.register_mode(plan_definition());
        submit_plan::register_submit_plan_tool(ctx)?;
        plan_step::register_plan_step_tool(
            ctx,
            self.arc()
                .map(|arc| Arc::downgrade(&arc))
                .unwrap_or_default(),
        )?;
        let plugin = self.arc();
        let handler: CommandHandler = Arc::new(move |args: &str| {
            let args = args.to_owned();
            let plugin = plugin.clone();
            Box::pin(async move {
                match plugin {
                    Some(plugin) => handle_plan_command(&plugin, &args).await,
                    None => CommandOutcome {
                        ok: false,
                        error: Some(
                            "The plan builtin has no session handle; restart the session."
                                .to_owned(),
                        ),
                    },
                }
            })
        });
        ctx.register_command_full(
            COMMAND_NAME,
            Some(
                "The plan of record: /plan status | /plan panel | /plan approve [id] | \
                 /plan deny [id] [feedback] | /plan clear. \
                 The plan lives next to the session in <session>.plan.json.",
            ),
            Some("[status|panel|approve|deny|clear|enter|exit]"),
            false,
            Some(CommandBackend::Rust(handler)),
        );
        // `ctrl+shift+n` opens the plan panel, the same surface as
        // `/plan panel`. Registered here rather than in the mode host: the
        // plan is this plugin's, and a host without `builtin:plan` has no
        // plan to show.
        let shortcut_plugin = self.arc();
        let shortcut: crate::plugins::ShortcutHandler = Arc::new(move || {
            let plugin = shortcut_plugin.clone();
            Box::pin(async move {
                match plugin {
                    Some(plugin) => match open_plan_panel(&plugin).await {
                        Ok(()) => CommandOutcome {
                            ok: true,
                            error: None,
                        },
                        Err(message) => CommandOutcome {
                            ok: false,
                            error: Some(message),
                        },
                    },
                    None => CommandOutcome {
                        ok: false,
                        error: Some(
                            "The plan builtin has no session handle; restart the session."
                                .to_owned(),
                        ),
                    },
                }
            })
        });
        ctx.register_shortcut(
            PANEL_SHORTCUT,
            Some("Open the plan of record"),
            Some(crate::plugins::ShortcutBackend::Rust(shortcut)),
        );
        // One-key mode toggle. It needs the mode host (`builtin:mode`) to
        // actually switch; without it the command reports that, exactly like
        // `/mode plan` does.
        let toggle_plugin = self.arc();
        let toggle: crate::plugins::ShortcutHandler = Arc::new(move || {
            let plugin = toggle_plugin.clone();
            Box::pin(async move { toggle_plan_mode(plugin.as_deref()) })
        });
        ctx.register_shortcut(
            TOGGLE_SHORTCUT,
            Some("Toggle plan mode"),
            Some(crate::plugins::ShortcutBackend::Rust(toggle)),
        );
        Ok(())
    }

    fn on_context(&self, ctx: &PluginContext) {
        *self
            .context
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(ctx.clone());
        self.subscribe_panel_open(ctx);
    }
}

/// `/plan` — read the plan of record, or open its panel.
///
/// A *reader*, deliberately: the model writes the plan through `submit_plan`
/// and the user decides it through `/approvals`, so a user command that edited
/// the plan would be a third writer to one file. `clear` only withdraws a plan
/// that no longer matters (a decided one lives on in its execution contract).
async fn handle_plan_command(plugin: &PlanPlugin, args: &str) -> CommandOutcome {
    let path = match plugin.plan_path() {
        Ok(path) => path,
        Err(message) => {
            return CommandOutcome {
                ok: false,
                error: Some(message),
            }
        }
    };
    let plan = match pir_builtin_mode::PlanFile::read(&path) {
        Ok(plan) => plan,
        Err(error) => {
            return CommandOutcome {
                ok: false,
                error: Some(format!("Cannot read {}: {error}", path.display())),
            }
        }
    };
    let mut parts = args.trim().splitn(2, char::is_whitespace);
    let subcommand = parts.next().unwrap_or("");
    let rest = parts.next().unwrap_or("").trim();
    match subcommand {
        "" | "enter" | "exit" => {
            // `/plan` is the natural toggle: bare `/plan` flips the mode,
            // `enter`/`exit` state the direction explicitly. `/plan status`
            // remains the reader.
            let target = match subcommand {
                "enter" => Some("plan"),
                "exit" => Some("normal"),
                _ => None,
            };
            match set_plan_mode(Some(plugin), target) {
                CommandOutcome { ok: true, .. } => CommandOutcome {
                    ok: true,
                    error: Some(match target {
                        Some("plan") => "Entering plan mode.".to_owned(),
                        Some("normal") => "Leaving plan mode.".to_owned(),
                        _ => "Toggled plan mode. /plan status reads the plan of record.".to_owned(),
                    }),
                },
                outcome => outcome,
            }
        }
        "status" => match plan {
            None => CommandOutcome {
                ok: true,
                error: Some(format!(
                    "No plan yet for this session ({} is absent).\n\
                     Switch with /mode plan (or alt+m); the model will submit one.",
                    path.display()
                )),
            },
            Some(plan) => {
                let (done, total) = plan.progress();
                let mut lines = vec![format!("Plan of record: {}", path.display())];
                let session_path = plugin
                    .context()
                    .as_ref()
                    .and_then(|context| context.session())
                    .and_then(crate::plugins::builtin::mode::session_file_of);
                let (awaiting, decision) = plan_state(
                    session_path.as_deref().map(std::path::Path::as_ref),
                    plan.approval.as_deref(),
                );
                lines.push(format!(
                    "Steps: {done}/{total} done · {}",
                    plan.status_phrase(awaiting, decision)
                ));
                for task in &plan.tasks {
                    // `○` pending, `◐` in progress, `✓` done — the same
                    // glyphs both panels use.
                    let mark = match task.status {
                        pir_builtin_mode::PlanTaskStatus::Done => '✓',
                        pir_builtin_mode::PlanTaskStatus::InProgress => '◐',
                        pir_builtin_mode::PlanTaskStatus::Pending => '○',
                    };
                    lines.push(format!("  {mark} {}. {}", task.id, task.subject));
                }
                if !plan.verification.is_empty() {
                    lines.push("Acceptance:".to_owned());
                    for command in &plan.verification {
                        lines.push(format!("  $ {command}"));
                    }
                }
                CommandOutcome {
                    ok: true,
                    error: Some(lines.join("\n")),
                }
            }
        },
        "panel" => match open_plan_panel(plugin).await {
            Ok(()) => CommandOutcome {
                ok: true,
                error: None,
            },
            Err(message) => CommandOutcome {
                ok: false,
                error: Some(message),
            },
        },
        "approve" | "deny" => {
            let Some(plan) = plan else {
                return CommandOutcome {
                    ok: false,
                    error: Some("No plan of record to decide.".to_owned()),
                };
            };
            let session_path = plugin
                .context()
                .as_ref()
                .and_then(|context| context.session())
                .and_then(crate::plugins::builtin::mode::session_file_of);
            let default_id = plan.approval.clone().unwrap_or_default();
            // `approve [id]`; `deny [id] [feedback]`. An explicit id is a
            // `p…` token; anything else is feedback for the sidecar's plan,
            // so `/plan deny needs a smaller step` works without repeating
            // an id the user never saw.
            let mut tokens = rest.splitn(2, char::is_whitespace);
            let first = tokens.next().unwrap_or("");
            let remainder = tokens.next().unwrap_or("").trim();
            let looks_like_id = first.starts_with('p')
                && first.len() >= 9
                && first[1..].chars().all(|ch| ch.is_ascii_hexdigit());
            let (id, feedback) = if looks_like_id {
                (
                    first.to_owned(),
                    (subcommand == "deny").then(|| remainder.to_owned()),
                )
            } else {
                let feedback = if subcommand == "deny" {
                    (!rest.is_empty()).then(|| rest.to_owned())
                } else {
                    None
                };
                (default_id.clone(), feedback)
            };
            if id.is_empty() {
                return CommandOutcome {
                    ok: false,
                    error: Some("No approval id: submit a plan first.".to_owned()),
                };
            }
            // Only the plan of record is decidable. An older pending record
            // stays in the journal for audit, but approving it would install
            // its stale contract over the newer plan.
            if plan.approval.as_deref() != Some(id.as_str()) {
                return CommandOutcome {
                    ok: false,
                    error: Some(format!(
                        "Plan approval {id} is no longer the plan of record (current: {}). \
                         Run /plan status or decide it in /approvals.",
                        plan.approval.as_deref().unwrap_or("none")
                    )),
                };
            }
            // The decision must name a plan record that is actually pending.
            // Checking the *sidecar's* id before parsing let an explicit id
            // settle a different (even worker) record.
            let (awaiting, _) = plan_state(
                session_path.as_deref().map(std::path::Path::as_ref),
                Some(&id),
            );
            if !awaiting {
                return CommandOutcome {
                    ok: false,
                    error: Some(format!(
                        "Plan approval {id} is not pending. Run /plan status to see where it stands."
                    )),
                };
            }
            let approved = subcommand == "approve";
            if !plugin.emit_decision(&id, approved, feedback.as_deref().filter(|f| !f.is_empty())) {
                return CommandOutcome {
                    ok: false,
                    error: Some(
                        "This host has no mode approval host (builtin:mode), so the decision \
                         was not delivered. /mode plan needs that plugin."
                            .to_owned(),
                    ),
                };
            }
            // The event bus is fire-and-forget: emitting succeeds even when no
            // `builtin:mode` subscriber exists in this host. Confirm against
            // the journal, exactly as the panel's `decide()` does, or the
            // command reports "Approved" for a decision nobody applied.
            let expected = if approved { "approved" } else { "denied" };
            if plan_state(
                session_path.as_deref().map(std::path::Path::as_ref),
                Some(&id),
            )
            .1 != Some(expected)
            {
                return CommandOutcome {
                    ok: false,
                    error: Some(format!(
                        "The decision for plan {id} was not applied — this host has no \
                         builtin:mode subscriber. Run /approvals instead."
                    )),
                };
            }
            CommandOutcome {
                ok: true,
                error: Some(if approved {
                    format!("Approved plan {id}; switching to normal mode to execute it.")
                } else {
                    format!("Denied plan {id}. Still in plan mode; revise it and submit again.")
                }),
            }
        }
        "clear" => {
            let Some(plan) = plan else {
                return CommandOutcome {
                    ok: true,
                    error: Some("Nothing to clear.".to_owned()),
                };
            };
            // An approved plan executing under a contract is the running work;
            // deleting its sidecar would strand `plan_step` and the panel's
            // progress. Only an undecided plan may be cleared.
            //
            // `--force` is the exit: the user asked to abandon the contract.
            // It cancels the contract through the mode host (which journals
            // the cancellation) and KEEPS the sidecar as the audit record —
            // deleting it would erase what was approved and strand the step
            // ordinals.
            let force = rest
                .split_whitespace()
                .any(|token| token.eq_ignore_ascii_case("--force"));
            let session_path = plugin
                .context()
                .as_ref()
                .and_then(|context| context.session())
                .and_then(crate::plugins::builtin::mode::session_file_of);
            let (awaiting, decision) = plan_state(
                session_path.as_deref().map(std::path::Path::as_ref),
                plan.approval.as_deref(),
            );
            if !awaiting && decision == Some("approved") {
                if !force {
                    return CommandOutcome {
                        ok: false,
                        error: Some(format!(
                            "Plan {} was approved and is executing; its sidecar is the live \
                             checklist. Finish the run, or run /plan clear --force to abandon \
                             it (the file is kept for audit).",
                            plan.approval.as_deref().unwrap_or("(unknown)")
                        )),
                    };
                }
                let id = plan.approval.clone().unwrap_or_default();
                let cancelled = plugin.cancel_contract(&id);
                return CommandOutcome {
                    ok: cancelled,
                    error: Some(if cancelled {
                        format!(
                            "Plan contract {id} cancelled. The file at {} is kept for audit; \
                             delete it yourself if you want it gone.",
                            path.display()
                        )
                    } else {
                        format!(
                            "Could not cancel plan contract {id}: this host has no mode host \
                             (builtin:mode) to release it."
                        )
                    }),
                };
            }
            let mut note = String::new();
            if awaiting {
                if let Some(id) = plan.approval.as_deref() {
                    // Same fire-and-forget caveat as `/plan approve`: only
                    // claim the withdrawal when the journal records it.
                    let withdrawn =
                        plugin.emit_decision(id, false, Some("plan cleared by the user"))
                            && plan_state(
                                session_path.as_deref().map(std::path::Path::as_ref),
                                Some(id),
                            )
                            .1 == Some("denied");
                    if withdrawn {
                        note.push_str(&format!(" Withdrew pending approval {id}."));
                    } else {
                        note.push_str(&format!(
                            " Warning: approval {id} could not be withdrawn (no mode host)."
                        ));
                    }
                }
            }
            match std::fs::remove_file(&path) {
                Ok(()) => CommandOutcome {
                    ok: true,
                    error: Some(format!(
                        "Cleared the plan of record at {}.{note}",
                        path.display()
                    )),
                },
                Err(error) => CommandOutcome {
                    ok: false,
                    error: Some(format!("Could not clear {}: {error}", path.display())),
                },
            }
        }
        other => CommandOutcome {
            ok: false,
            error: Some(format!(
                "Unknown /plan subcommand `{other}`. Use /plan status | /plan panel | \
                 /plan approve [id] | /plan deny [id] [feedback] | /plan clear."
            )),
        },
    }
}

/// The three pieces a status surface needs about a submitted plan: whether a
/// decision is still queued, and — when one was made — which way it went.
///
/// The sidecar's `approval` field is only the decision id written at
/// submission, so it cannot answer either question. The journal can, and a
/// denied plan is the case that matters: a deny clears the in-memory submission
/// and never rewrites the sidecar, so reading "id present, nothing queued" as
/// approval reported a rejected plan as `approval <id>`.
fn plan_state(
    session_path: Option<&std::path::Path>,
    approval: Option<&str>,
) -> (bool, Option<&'static str>) {
    let Some(session_path) = session_path else {
        return (false, None);
    };
    // `journal_snapshot` swaps the journal with a temp-file rename, so a
    // caller that JUST caused a decision can read during the microsecond the
    // path is absent; `read_state` maps that to `None`, which every caller
    // here interprets as a real answer ("not pending" / "not applied"). Retry
    // only for the missing-file shape: a readable journal is authoritative
    // immediately, and a genuine absence is reported after the short window.
    let read = || -> Option<pir_builtin_mode::JournalState> {
        let deadline = std::time::Instant::now() + std::time::Duration::from_millis(250);
        loop {
            if let Some(state) = pir_builtin_mode::read_state(session_path) {
                return Some(state);
            }
            if std::time::Instant::now() >= deadline {
                return None;
            }
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
    };
    // ONE read: `awaiting` and `decision` must describe the same journal. Two
    // reads could straddle a snapshot rewrite and report a decision that the
    // same call also calls "still pending".
    let state = read();
    // Only this plan's record: a superseded submission keeps its own
    // `Requested` record, and "any plan record is pending" made an approved
    // plan read as awaiting for as long as the stale request lived.
    let awaiting = approval.is_some_and(|id| {
        state.as_ref().is_some_and(|state| {
            state.approvals.iter().any(|record| {
                record.kind == ApprovalKind::Plan && record.id == id && record.is_pending()
            })
        })
    });
    let decision = approval.and_then(|id| {
        state
            .as_ref()
            .and_then(|state| crate::plugins::builtin::mode::plan_decision_in(state, id))
    });
    (awaiting, decision)
}

/// `alt+m` toggles plan mode by publishing on the bus; `builtin:mode` owns the
/// actual switch (it is the only component that owns the session mode).
fn toggle_plan_mode(plugin: Option<&PlanPlugin>) -> CommandOutcome {
    set_plan_mode(plugin, None)
}

/// Ask the mode host to enter (`Some("plan")`), leave (`Some("normal")`) or
/// toggle (`None`) plan mode. One bus message keeps the decision in the host
/// that owns the mode state.
fn set_plan_mode(plugin: Option<&PlanPlugin>, target: Option<&str>) -> CommandOutcome {
    let Some(plugin) = plugin else {
        return CommandOutcome {
            ok: false,
            error: Some("The plan builtin has no session handle; restart the session.".to_owned()),
        };
    };
    match plugin.context() {
        Some(context) if context.events_arc().is_some() => {
            if let Some(events) = context.events_arc() {
                let payload = match target {
                    Some(target) => serde_json::json!({ "target": target }),
                    None => serde_json::json!({}),
                };
                events.emit(PLAN_TOGGLE_CHANNEL, payload);
            }
            CommandOutcome {
                ok: true,
                error: None,
            }
        }
        _ => CommandOutcome {
            ok: false,
            error: Some(
                "Plan mode needs the mode host (builtin:mode); this host does not provide it."
                    .to_owned(),
            ),
        },
    }
}

/// Open the plan panel through the same overlay slot `/todos` and the mode
/// panel use.
async fn open_plan_panel(plugin: &PlanPlugin) -> Result<(), String> {
    let context = plugin
        .context()
        .ok_or_else(|| "No active session to show a plan for.".to_owned())?;
    let Some(ui) = context.ui_arc() else {
        return Err("This host has no UI; use /plan status to read the plan.".to_owned());
    };
    let path = plugin.plan_path()?;
    let session_path = plugin
        .context()
        .and_then(|context| context.session_arc())
        .and_then(|session| crate::plugins::builtin::mode::session_file_of(session.as_ref()));
    let factory: Arc<dyn OverlayComponentFactory> = Arc::new(PlanPanelFactory {
        path: Arc::new(path),
        session_path,
        events: context.events_arc(),
        ui: Some(Arc::clone(&ui)),
    });
    ui.custom(
        factory,
        DialogOptions::with_timeout(std::time::Duration::from_secs(60 * 60)),
    )
    .await
    .map_err(|error| format!("The plan panel could not be shown: {error}"))?;
    Ok(())
}

/// Builds one [`PlanPanel`] per `custom` call.
struct PlanPanelFactory {
    path: Arc<std::path::PathBuf>,
    /// The transcript the plan belongs to: the journal beside it is the only
    /// record of whether a plan decision is still pending.
    session_path: Option<Arc<std::path::Path>>,
    /// Decision delivery: a panel key emits on the mode host's channel.
    events: Option<Arc<dyn EventService>>,
    /// Used by `r` to pre-fill `/plan deny <id> <feedback>` in the editor.
    ui: Option<Arc<dyn UiService>>,
}

impl OverlayComponentFactory for PlanPanelFactory {
    fn create(&self, done: OverlayDone) -> Option<Arc<dyn OverlayComponent>> {
        Some(Arc::new(PlanPanel {
            path: Arc::clone(&self.path),
            session_path: self.session_path.clone(),
            events: self.events.clone(),
            ui: self.ui.clone(),
            done,
            closed: AtomicBool::new(false),
            cache: std::sync::Mutex::new(None),
            reads: Arc::new(std::sync::atomic::AtomicUsize::new(0)),
            decision: std::sync::Mutex::new(None),
            offset: std::sync::atomic::AtomicUsize::new(0),
            to_end: AtomicBool::new(false),
            viewport: std::sync::atomic::AtomicUsize::new(1),
        }))
    }
}

/// Test seam: build the panel over explicit paths without a plugin context.
/// The returned handle carries the rebuild counter so a test can prove a
/// second render of unchanged files is a cache hit (no parse) while touching
/// either file forces exactly one rebuild.
#[doc(hidden)]
#[derive(Clone)]
pub struct PlanPanelTestHandle {
    pub component: Arc<dyn OverlayComponent>,
    /// Full parse+render count; incremented only on a cache miss.
    pub reads: Arc<std::sync::atomic::AtomicUsize>,
}

/// Test seam: the panel over explicit paths, plus its rebuild counter.
#[doc(hidden)]
pub fn plan_panel_for_tests(
    plan_path: std::path::PathBuf,
    session_path: Option<Arc<std::path::Path>>,
) -> PlanPanelTestHandle {
    plan_panel_for_tests_with_events(plan_path, session_path, None, None)
}

/// Test seam: the panel with a decision bus and editor handle attached, so a
/// key test can drive the same production path a live host uses.
#[doc(hidden)]
pub fn plan_panel_for_tests_with_events(
    plan_path: std::path::PathBuf,
    session_path: Option<Arc<std::path::Path>>,
    events: Option<Arc<dyn EventService>>,
    ui: Option<Arc<dyn UiService>>,
) -> PlanPanelTestHandle {
    let reads = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let component: Arc<dyn OverlayComponent> = Arc::new(PlanPanel {
        path: Arc::new(plan_path),
        session_path,
        events,
        ui,
        done: Arc::new(|_| {}),
        closed: AtomicBool::new(false),
        cache: std::sync::Mutex::new(None),
        reads: Arc::clone(&reads),
        decision: std::sync::Mutex::new(None),
        offset: std::sync::atomic::AtomicUsize::new(0),
        to_end: AtomicBool::new(false),
        viewport: std::sync::atomic::AtomicUsize::new(1),
    });
    PlanPanelTestHandle { component, reads }
}

/// Test seam: the `(plan, journal)` fingerprint the frame cache keys on.
#[doc(hidden)]
pub fn plan_panel_fingerprint_for_tests(
    plan_path: &std::path::Path,
    session_path: Option<&std::path::Path>,
) -> PlanPanelFingerprint {
    plan_panel_fingerprint(plan_path, session_path)
}

/// Test seam: `<session>.plan.json`, without a plugin context.
#[doc(hidden)]
pub fn plan_path_for_tests(session_path: &std::path::Path) -> std::path::PathBuf {
    pir_builtin_mode::plan_path(session_path)
}

/// One file's `(modified, len)` as the fingerprint records it.
#[doc(hidden)]
pub type PlanFileStamp = (std::time::SystemTime, u64);

/// The full-screen plan panel.
///
/// Reads the sidecar (and the journal behind `plan_state`) only when their
/// `(mtime, len)` fingerprint moved: the panel asks for a new frame ~4 times a
/// second while a plan submission/decision is at most a few milliseconds of
/// work, and the previous per-frame read re-parsed both JSON files for every
/// tick (`live_refresh` below).
struct PlanPanel {
    path: Arc<std::path::PathBuf>,
    session_path: Option<Arc<std::path::Path>>,
    /// Decision delivery to `builtin:mode` (absent in the test seam).
    events: Option<Arc<dyn EventService>>,
    /// Used by `r` to pre-fill the deny-with-feedback command.
    ui: Option<Arc<dyn UiService>>,
    done: OverlayDone,
    closed: AtomicBool,
    /// Fingerprint of `(sidecar, journal)` at the last read and the rendered
    /// rows for it. The rendered rows are width-dependent, so the width is
    /// part of the cache key.
    cache: std::sync::Mutex<Option<(PlanPanelFingerprint, usize, Vec<String>)>>,
    /// Cache-miss counter (the test seam above; free in production).
    reads: Arc<std::sync::atomic::AtomicUsize>,
    /// The decision this panel took (`(id, approved)`), so a key handler can
    /// close exactly once and a test can read what was emitted.
    decision: std::sync::Mutex<Option<(String, bool)>>,
    /// First row of the scrollable body, in rendered-row coordinates.
    offset: std::sync::atomic::AtomicUsize,
    /// Set by `G`: the next render jumps to the last page. A flag (not
    /// `usize::MAX`) so a subsequent `k` scrolls up from the true end.
    to_end: AtomicBool,
    /// Last visible body height handed in by the host; `PgUp/PgDn` step by it.
    viewport: std::sync::atomic::AtomicUsize,
}

/// `(modified, len)` of the sidecar and journal: any write moves at least one
/// of the two, and a filesystem that reports neither change returns the cached
/// rows — the plan did not change.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct PlanPanelFingerprint {
    pub plan: Option<PlanFileStamp>,
    pub journal: Option<PlanFileStamp>,
}

fn plan_panel_fingerprint(
    plan_path: &std::path::Path,
    session_path: Option<&std::path::Path>,
) -> PlanPanelFingerprint {
    let stat = |path: &std::path::Path| {
        std::fs::metadata(path)
            .ok()
            .and_then(|metadata| Some((metadata.modified().ok()?, metadata.len())))
    };
    PlanPanelFingerprint {
        plan: stat(plan_path),
        journal: session_path
            .map(pir_builtin_mode::journal_path)
            .as_deref()
            .and_then(stat),
    }
}

impl PlanPanel {
    fn close(&self) {
        if self.closed.swap(true, std::sync::atomic::Ordering::SeqCst) {
            return;
        }
        (self.done)(JsonValue::Null);
    }

    fn rows(&self, width: usize) -> Vec<String> {
        let fingerprint =
            plan_panel_fingerprint(&self.path, self.session_path.as_deref().map(AsRef::as_ref));
        if let Some((cached, cached_width, lines)) = self
            .cache
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .as_ref()
        {
            if *cached == fingerprint && *cached_width == width {
                return lines.clone();
            }
        }
        let lines = self.build_rows(width);
        self.reads
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        *self
            .cache
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) =
            Some((fingerprint, width, lines.clone()));
        lines
    }

    /// One full parse + render: the sidecar JSON and the journal replay behind
    /// `plan_state`, both only when [`Self::rows`]'s fingerprint moved.
    fn build_rows(&self, width: usize) -> Vec<String> {
        let plan = match pir_builtin_mode::PlanFile::read(&self.path) {
            Ok(plan) => plan,
            Err(error) => {
                return vec![
                    clip("Plan · unreadable sidecar", width),
                    String::new(),
                    clip(&format!("  {}: {error}", self.path.display()), width),
                    String::new(),
                    clip("Esc closes · /plan status reports the same error", width),
                ]
            }
        };
        let Some(plan) = plan else {
            return vec![
                clip("Plan · no plan submitted yet", width),
                String::new(),
                clip(
                    "Switch with /mode plan (or alt+m); the model submits a plan with submit_plan.",
                    width,
                ),
            ];
        };
        let (done, total) = plan.progress();
        // One phrase helper shared with the band and the mode panel: the
        // sidecar's `approval` is the id written at submission, so the verdict
        // has to come from the journal's records.
        let (awaiting, decision) =
            plan_state(self.session_path.as_deref(), plan.approval.as_deref());
        let header = format!(
            "Plan · {done}/{total} steps · {}",
            plan.status_phrase(awaiting, decision)
        );
        let mut lines = vec![clip(&header, width)];
        // The sidecar gets its own row: a long path used to shove the status
        // out of the header, and the path is the one durable artefact the user
        // can open outside the session.
        lines.push(clip(&format!("  file: {}", self.path.display()), width));
        if !plan.plan.trim().is_empty() {
            lines.push(String::new());
            lines.push(clip("Plan:", width));
            for line in
                pir_builtin_mode::panel::wrap_display(plan.plan.trim(), width.saturating_sub(2), 60)
            {
                lines.push(format!("  {line}"));
            }
        }
        if let Some(approach) = plan
            .approach
            .as_deref()
            .map(str::trim)
            .filter(|text| !text.is_empty())
        {
            lines.push(String::new());
            lines.push(clip("Approach:", width));
            for line in pir_builtin_mode::panel::wrap_display(approach, width.saturating_sub(2), 60)
            {
                lines.push(format!("  {line}"));
            }
        }
        lines.push(String::new());
        if plan.tasks.is_empty() {
            lines.push(clip(
                "  steps: none declared — the plan is incomplete",
                width,
            ));
        } else {
            for task in &plan.tasks {
                // `○` pending, `◐` in progress, `✓` done — the same glyph
                // shapes the todo dock and the mode panel use.
                let mark = match task.status {
                    pir_builtin_mode::PlanTaskStatus::Done => '✓',
                    pir_builtin_mode::PlanTaskStatus::InProgress => '◐',
                    pir_builtin_mode::PlanTaskStatus::Pending => '○',
                };
                lines.push(clip(
                    &format!("  {mark} {}. {}", task.id, task.subject),
                    width,
                ));
                if let Some(acceptance) = task
                    .acceptance
                    .as_deref()
                    .map(str::trim)
                    .filter(|text| !text.is_empty())
                {
                    lines.push(clip(&format!("      ↳ {acceptance}"), width));
                }
            }
        }
        if !plan.files.is_empty() {
            lines.push(String::new());
            lines.push(clip("Files:", width));
            for file in &plan.files {
                let change = file.change.trim();
                if change.is_empty() {
                    lines.push(clip(&format!("  {}", file.path), width));
                } else {
                    lines.push(clip(&format!("  {} — {}", file.path, change), width));
                }
            }
        }
        if !plan.verification.is_empty() {
            lines.push(String::new());
            lines.push(clip("Acceptance commands:", width));
            for command in &plan.verification {
                lines.push(clip(&format!("  $ {command}"), width));
            }
        }
        if let Some(diff) = plan
            .diff
            .as_deref()
            .map(str::trim)
            .filter(|text| !text.is_empty())
        {
            lines.push(String::new());
            lines.push(clip("Diff (preview only):", width));
            for line in pir_builtin_mode::panel::wrap_display(diff, width.saturating_sub(2), 400) {
                lines.push(format!("  {line}"));
            }
        }
        lines.push(String::new());
        // The last row is the key hint; the host's truncation keeps it even
        // when the body overflows, and the panel never scrolls it away.
        lines.push(clip(
            if awaiting {
                "↑/↓ PgUp/PgDn scroll · a approve · w approve+delegate · d deny · r request changes · Esc closes"
            } else {
                "↑/↓ PgUp/PgDn scroll · /plan status prints it · Esc closes"
            },
            width,
        ));
        lines
    }

    /// Whether a decision is still waiting, from the same journal read the
    /// header uses (so `a`/`d` never claim to decide a settled plan).
    fn awaiting(&self) -> bool {
        let Ok(Some(plan)) = pir_builtin_mode::PlanFile::read(&self.path) else {
            return false;
        };
        plan_state(self.session_path.as_deref(), plan.approval.as_deref()).0
    }

    /// The id a decision would act on.
    fn approval_id(&self) -> Option<String> {
        pir_builtin_mode::PlanFile::read(&self.path)
            .ok()
            .flatten()
            .and_then(|plan| plan.approval)
    }

    /// Emit one decision on the mode host's bus channel.
    ///
    /// The bus is synchronous, so a subscribed `builtin:mode` has already
    /// journaled the decision when `emit` returns. Re-read the journal to
    /// confirm it: a host without the mode plugin (or with a subscriber that
    /// refused a non-plan id) must not look like a successful approval.
    fn decide(&self, approved: bool) -> bool {
        self.decide_with(approved, false)
    }

    /// `w`: approve and hand execution to the foreman (delegate the plan's
    /// tasks to workers instead of implementing them in this session).
    fn decide_with(&self, approved: bool, delegate: bool) -> bool {
        let Some(id) = self.approval_id() else {
            return false;
        };
        let Some(events) = self.events.as_ref() else {
            if let Some(ui) = self.ui.as_ref() {
                ui.notify(
                    crate::plugins::services::NotifyLevel::Warning,
                    "No mode approval host is attached; use /approvals.",
                );
            }
            return false;
        };
        events.emit(
            PLAN_DECISION_CHANNEL,
            serde_json::json!({
                "id": id,
                "approved": approved,
                "feedback": JsonValue::Null,
                "delegate": delegate,
            }),
        );
        let applied = plan_state(self.session_path.as_deref(), Some(&id)).1
            == Some(if approved { "approved" } else { "denied" });
        if !applied {
            if let Some(ui) = self.ui.as_ref() {
                ui.notify(
                    crate::plugins::services::NotifyLevel::Warning,
                    "The plan decision was not applied (no mode host). Use /approvals.",
                );
            }
            return false;
        }
        *self
            .decision
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Some((id, approved));
        true
    }

    /// `r`: hand the user an editable deny command instead of silently
    /// discarding editor input (the old `/approvals` review path did that).
    fn request_changes(&self) -> bool {
        let (Some(id), Some(ui)) = (self.approval_id(), self.ui.as_ref()) else {
            return false;
        };
        ui.set_editor_text(&format!("/plan deny {id} "));
        true
    }

    fn scroll_by(&self, delta: isize) {
        // Clamped only at zero here: the exact upper bound is a render-time
        // function of width (the body's row count), so `render` trims the
        // stored value to the last page on the next frame.
        let current = self.offset.load(std::sync::atomic::Ordering::SeqCst) as isize;
        self.offset.store(
            current.saturating_add(delta).max(0) as usize,
            std::sync::atomic::Ordering::SeqCst,
        );
    }

    fn scroll_offset(&self, rows: usize, viewport: usize) -> usize {
        self.offset
            .load(std::sync::atomic::Ordering::SeqCst)
            .min(rows.saturating_sub(viewport))
    }
}

impl OverlayComponent for PlanPanel {
    fn render(&self, context: &FactoryRenderContext<'_>) -> Vec<String> {
        let width = context.width.max(24);
        let all = self.rows(width);
        let Some(height) = context.height else {
            return all;
        };
        // Keep the final hint row fixed and page the rest. `height` already
        // excludes the frame chrome, so this is the exact row budget.
        let viewport = height.saturating_sub(1).max(1);
        self.viewport
            .store(viewport, std::sync::atomic::Ordering::SeqCst);
        if all.len() <= height {
            self.offset.store(0, std::sync::atomic::Ordering::SeqCst);
            return all;
        }
        let body = &all[..all.len().saturating_sub(1)];
        let hint = all.last().cloned().unwrap_or_default();
        let offset = if self.to_end.swap(false, std::sync::atomic::Ordering::SeqCst) {
            body.len().saturating_sub(viewport)
        } else {
            self.scroll_offset(body.len(), viewport)
        };
        self.offset
            .store(offset, std::sync::atomic::Ordering::SeqCst);
        let mut out: Vec<String> = body.iter().skip(offset).take(viewport).cloned().collect();
        // The scroll position belongs in the hint so a long plan never looks
        // complete when half of it is below the fold.
        let more = offset + viewport < body.len();
        let hint = if more || offset > 0 {
            format!("{hint}  [{}/{}]", offset + 1, body.len())
        } else {
            hint
        };
        out.push(hint);
        out
    }

    fn handle_input(&self, data: &str) {
        // The exact upper bound is a render-time function of width; the
        // handler only moves the offset and `render` trims it to the last
        // page. `viewport` is the last height the host handed in.
        let viewport = self
            .viewport
            .load(std::sync::atomic::Ordering::SeqCst)
            .max(1);
        match data {
            "\u{1b}" | "q" | "Q" => self.close(),
            // Arrow keys arrive as their terminal escape sequences; the
            // component gets raw chunks, not key events.
            "\u{1b}[A" | "k" => self.scroll_by(-1),
            "\u{1b}[B" | "j" => self.scroll_by(1),
            "\u{1b}[5~" => self.scroll_by(-(viewport as isize)),
            "\u{1b}[6~" => self.scroll_by(viewport as isize),
            "\u{1b}[H" | "\u{1b}[1~" | "g" => {
                self.to_end
                    .store(false, std::sync::atomic::Ordering::SeqCst);
                self.offset.store(0, std::sync::atomic::Ordering::SeqCst)
            }
            "\u{1b}[F" | "\u{1b}[4~" | "G" => {
                self.to_end.store(true, std::sync::atomic::Ordering::SeqCst)
            }
            "a" | "A" => {
                let decided = self.awaiting() && self.decide(true);
                if decided {
                    self.close();
                }
            }
            // Approve & delegate: install the same contract, then run the
            // execution in foreman mode so the plan's tasks go to workers.
            "w" | "W" => {
                let decided = self.awaiting() && self.decide_with(true, true);
                if decided {
                    self.close();
                }
            }
            "d" | "D" => {
                let decided = self.awaiting() && self.decide(false);
                if decided {
                    self.close();
                }
            }
            "r" | "R" => {
                let requested = self.awaiting() && self.request_changes();
                if requested {
                    self.close();
                }
            }
            _ => {}
        }
    }

    fn live_refresh(&self) -> bool {
        true
    }
}

fn clip(line: &str, width: usize) -> String {
    pir_builtin_mode::panel::clip(line, width)
}
