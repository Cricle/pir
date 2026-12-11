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
    DialogOptions, FactoryRenderContext, OverlayComponent, OverlayComponentFactory, OverlayDone,
};
use crate::plugins::source::PluginInfo;
use crate::plugins::{CommandBackend, CommandHandler, RegistrationContext};
use pir_builtin_mode::ApprovalKind;

pub mod submit_plan;

/// `builtin:plan` name (the `builtin:` prefix is added by [`PluginInfo`]).
pub const PLUGIN_NAME: &str = "plan";
/// The slash command that inspects and manages the plan of record.
pub const COMMAND_NAME: &str = "plan";
/// The chord that opens the plan panel. Free at the time of writing;
/// `ctrl+shift+m` (mode panel), `ctrl+shift+t` (todo) and `ctrl+shift+a`
/// (subagents) are taken.
pub const PANEL_SHORTCUT: &str = "ctrl+shift+n";
/// Prompt section this mode writes its contract into.
pub const PLAN_SECTION: &str = "plan_mode";

/// The plan contract injected into the system prompt while this mode is active.
///
/// Static on purpose: user input never becomes part of the system prompt
/// through this plugin.
pub const PLAN_PROMPT: &str = r#"<plan_mode>
You are in PLAN mode. The user explicitly enabled this mode.

Your job is to investigate and produce a concrete plan:
- Do not edit files, run mutating shell commands, or otherwise change the
  workspace. Those tools are hidden and blocked in this mode.
- Your model-facing tool surface is restricted to read-only tools and
  `subagent`; only read-only subagents (`scout`, `planner`, `reviewer`) are
  allowed. Never try to call an unlisted tool.
- Inspect the relevant files and repository state. You may delegate read-only
  investigation to scout/planner subagents.
- Produce a concrete plan: steps in order, files to change, risks, and how to
  verify the result. Do not execute the plan.
- When the plan is ready, call the `submit_plan` tool with the full plan text.
  `verification` is REQUIRED and must be a non-empty array of exact shell
  commands (for example ["cargo test"]); prose is rejected because it cannot
  be checked. The approved plan completes only when one of those commands runs
  and succeeds. For a deliverable that can run (a program, script, or page),
  at least one command must execute the delivered artifact's startup and first
  execution cycle; a parser, grep, or source inspection alone is not enough.
  If no safe runtime command exists, say so in the plan and name the closest
  executable check. That sends it to the user for approval. If the user approves,
  the session switches to normal mode and a follow-up message asks you to
  implement the approved plan. If the user denies or asks for changes, revise
  the plan and submit it again. Do not try to execute the plan before it is
  approved.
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
are still open. Write one task per step, in the order you intend to do them."#;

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
}

impl PlanPlugin {
    /// A standalone instance (tests, protocol shells). `/plan` cannot resolve a
    /// session through it; use [`Self::new_shared`] for a live host.
    pub fn new() -> Self {
        let mut info = PluginInfo::builtin(PLUGIN_NAME);
        info.replaceable = super::builtin_extension_def(PLUGIN_NAME)
            .is_some_and(|definition| definition.replaceable);
        Self {
            info,
            context: std::sync::RwLock::new(None),
            weak_self: std::sync::Weak::new(),
        }
    }

    /// The factory form: the plugin can hand its own handler an `Arc` to
    /// itself, which is how `/plan` reaches the bound session.
    pub fn new_shared() -> Arc<Self> {
        let mut info = PluginInfo::builtin(PLUGIN_NAME);
        info.replaceable = super::builtin_extension_def(PLUGIN_NAME)
            .is_some_and(|definition| definition.replaceable);
        Arc::new_cyclic(|weak_self| Self {
            info,
            context: std::sync::RwLock::new(None),
            weak_self: weak_self.clone(),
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
            .and_then(|session| session.session_path())
            .ok_or_else(|| {
                "This session has no transcript file, so it has no plan sidecar.".to_owned()
            })?;
        Ok(pir_builtin_mode::plan_path(path.as_ref()))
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
        // The definition is what makes this a mode; the tool is its exit.
        ctx.register_mode(plan_definition());
        submit_plan::register_submit_plan_tool(ctx)?;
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
        ctx.register_command(
            COMMAND_NAME,
            Some(
                "The plan of record: /plan status | /plan panel | /plan clear. \
                 The plan lives next to the session in <session>.plan.json.",
            ),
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
        Ok(())
    }

    fn on_context(&self, ctx: &PluginContext) {
        *self
            .context
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(ctx.clone());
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
    let plan = pir_builtin_mode::PlanFile::read(&path).ok().flatten();
    match args.trim() {
        "" | "status" => match plan {
            None => CommandOutcome {
                ok: true,
                error: Some(format!(
                    "No plan yet for this session ({} is absent).\n\
                     Switch with /mode plan and the model will submit one.",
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
                    .and_then(|session| session.session_path());
                let (awaiting, decision) = plan_state(
                    session_path.as_deref().map(std::path::Path::as_ref),
                    plan.approval.as_deref(),
                );
                lines.push(format!(
                    "Steps: {done}/{total} done · {}",
                    plan.status_phrase(awaiting, decision)
                ));
                for task in &plan.tasks {
                    // `○` for pending, the glyph both panels use; `·` reads as
                    // a segment separator next to ` · ` joined fields.
                    let mark = if task.status.is_done() { '✓' } else { '○' };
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
        "clear" => {
            if plan.is_none() {
                return CommandOutcome {
                    ok: true,
                    error: Some("Nothing to clear.".to_owned()),
                };
            }
            match std::fs::remove_file(&path) {
                Ok(()) => CommandOutcome {
                    ok: true,
                    error: Some(format!("Cleared the plan of record at {}.", path.display())),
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
                "Unknown /plan subcommand `{other}`. Use /plan status | /plan panel | /plan clear."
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
    // Only this plan's record: a superseded submission keeps its own
    // `Requested` record, and "any plan record is pending" made an approved
    // plan read as awaiting for as long as the stale request lived.
    let awaiting = approval.is_some_and(|id| {
        pir_builtin_mode::read_state(session_path).is_some_and(|state| {
            state.approvals.iter().any(|record| {
                record.kind == ApprovalKind::Plan && record.id == id && record.is_pending()
            })
        })
    });
    let decision = approval
        .and_then(|id| crate::plugins::builtin::mode::plan_decision(session_path, id))
        .filter(|decision| *decision != "expired");
    (awaiting, decision)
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
        .and_then(|session| session.session_path());
    let factory: Arc<dyn OverlayComponentFactory> = Arc::new(PlanPanelFactory {
        path: Arc::new(path),
        session_path,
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
}

impl OverlayComponentFactory for PlanPanelFactory {
    fn create(&self, done: OverlayDone) -> Option<Arc<dyn OverlayComponent>> {
        Some(Arc::new(PlanPanel {
            path: Arc::clone(&self.path),
            session_path: self.session_path.clone(),
            done,
            closed: AtomicBool::new(false),
            cache: std::sync::Mutex::new(None),
            reads: Arc::new(std::sync::atomic::AtomicUsize::new(0)),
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
    let reads = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let component: Arc<dyn OverlayComponent> = Arc::new(PlanPanel {
        path: Arc::new(plan_path),
        session_path,
        done: Arc::new(|_| {}),
        closed: AtomicBool::new(false),
        cache: std::sync::Mutex::new(None),
        reads: Arc::clone(&reads),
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
    done: OverlayDone,
    closed: AtomicBool,
    /// Fingerprint of `(sidecar, journal)` at the last read and the rendered
    /// rows for it. The rendered rows are width-dependent, so the width is
    /// part of the cache key.
    cache: std::sync::Mutex<Option<(PlanPanelFingerprint, usize, Vec<String>)>>,
    /// Cache-miss counter (the test seam above; free in production).
    reads: Arc<std::sync::atomic::AtomicUsize>,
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
        let plan = pir_builtin_mode::PlanFile::read(&self.path).ok().flatten();
        let Some(plan) = plan else {
            return vec![
                clip("Plan · no plan submitted yet", width),
                String::new(),
                clip(
                    "Switch with /mode plan; the model submits a plan with submit_plan.",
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
        lines.push(String::new());
        for task in &plan.tasks {
            // `○` for pending, the same glyph the todo dock and the mode panel
            // use; `·` read as another segment separator once the header joined
            // its fields with ` · `.
            let mark = if task.status.is_done() { '✓' } else { '○' };
            lines.push(clip(
                &format!("  {mark} {}. {}", task.id, task.subject),
                width,
            ));
        }
        if !plan.verification.is_empty() {
            lines.push(String::new());
            lines.push(clip("Acceptance commands:", width));
            for command in &plan.verification {
                lines.push(clip(&format!("  $ {command}"), width));
            }
        }
        lines.push(String::new());
        lines.push(clip(
            "Esc closes · /plan status prints it · /approvals decides",
            width,
        ));
        lines
    }
}

impl OverlayComponent for PlanPanel {
    fn render(&self, context: &FactoryRenderContext<'_>) -> Vec<String> {
        self.rows(context.width.max(24))
    }

    fn handle_input(&self, data: &str) {
        match data {
            "\u{1b}" | "q" | "Q" => self.close(),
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
