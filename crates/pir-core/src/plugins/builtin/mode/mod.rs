//! `builtin:mode` — the user-triggered session mode command.
//!
//! Modes:
//!
//! - `normal`: the pre-mode behavior.
//! - `foreman`: the main session is a read-only router. It delegates every
//!   workspace mutation to the existing `subagent` tool and must pass an
//!   independent `reviewer` before finishing.
//! - `plan`: read-only investigation and a concrete plan; mutations are
//!   blocked and only read-only subagents are allowed.
//!
//! The plugin is deliberately small and does not touch the subagent tool or
//! its child-session engine. It uses the existing plugin seams:
//!
//! - `/mode` is a Rust-backed command, so only the user can switch modes (it
//!   is not a model-visible tool);
//! - `before_agent_start` adds the active mode contract as a prompt section;
//! - `tool_call` blocks direct mutating tools and records
//!   worker/reviewer `subagent` calls;
//! - `agent_before_settle` turns a missing or failed reviewer into a bounded
//!   continuation (at most [`MAX_GATE_NUDGES`] times) and marks the run
//!   `UNVERIFIED` when that budget is exhausted;
//! - `hidden_tool_declarations` removes the unusable tools from the
//!   model-facing request, so the model does not waste a turn on a blocked
//!   call (the `tool_call` gate remains the execution fence);
//! - `StatusService` renders the mode/phase cells and `UiService` posts the
//!   mode-change and gate notices.
//!
//! Mode selection is persisted in a tiny sidecar next to the session file
//! (`<session>.mode.json`) and restored on resume/reload. The worker/reviewer
//! gate state is reconstructed from the session transcript, so a resumed
//! foreman session continues with the same pending verification. Ephemeral
//! sessions (no session file) keep the mode in memory only.
//!
//! Worker child sessions load their own `ModePlugin` instance, whose state
//! starts at `Normal`; foreman/plan restrictions therefore never leak into
//! the existing single/parallel/chain subagent execution.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU8, Ordering};
use std::sync::{Arc, RwLock};

use serde_json::{Map, Value};

use pir_builtin_mode::report as delivery_report;

use crate::extensions::CommandOutcome;
use crate::extensions::RendererOutcome;
use crate::plugins::mode_registry::SubagentPolicy;
use crate::plugins::plugin::{
    AgentPlugin, CommandBackend, CommandHandler, EventInterest, PluginContext, PluginEvent,
    PluginEventOutcome, PluginFuture, RegistrationContext,
};
use crate::plugins::services::{
    DeliverAs, DialogOptions, MessageRenderer, NotifyLevel, SelectOption, SendUserMessageOptions,
    UserContent, WidgetPlacement,
};
use crate::plugins::source::PluginInfo;
use crate::plugins::ShortcutBackend;

mod approvals;
mod journal;
mod overlay;
pub mod panel;
mod settings;

pub(crate) use approvals::ApprovalKind as ModeApprovalKind;
use approvals::{now_ms, ApprovalKind, ApprovalRecord, ApprovalState};
/// Re-exported so integration tests can build the exact contracts the gate
/// distinguishes (declared check vs approved plan).
pub use journal::{ExecutionContract, Verification};
use journal::{JournalEvent, JournalState};
pub(crate) use settings::{ApprovalMode, ModeSettings, RouterMode};

/// The decision seam the panel reports its keys through, for the tests that
/// pin `a`/`d`/`r` without a terminal.
#[doc(hidden)]
pub use overlay::foreman_panel_decider_for_tests;
/// The foreman panel, built around a supplied snapshot source. Exposed for
/// the integration tests that pin the panel's own behaviour (render, key
/// handling, live refresh); production opens it through `/foreman panel` or
/// `ctrl+shift+m`, which build the source from the live [`ModeState`].
#[doc(hidden)]
pub use overlay::foreman_panel_for_tests;

/// The live [`ForemanSnapshot`](panel::ForemanSnapshot) the band and panel
/// render, read from the plugin the host bound.
///
/// A test seam: integration tests must assert the PRODUCTION path
/// (`subagents_progress` → `parse_worker_lines` → `usage_line_from`), not a
/// hand-built snapshot, or a field-name mismatch in the parser passes the
/// test. Returns `None` for a plugin that is not the mode builtin.
#[doc(hidden)]
pub fn foreman_snapshot_for_tests(plugin: &dyn AgentPlugin) -> Option<panel::ForemanSnapshot> {
    plugin
        .as_any()?
        .downcast_ref::<ModePlugin>()
        .map(|plugin| plugin.state.foreman_snapshot())
}

/// Whether the boundary payload holds a passing reviewer verdict for `call_id`.
///
/// A test seam: the two accepted payload shapes (the synchronous shell and the
/// background `custom_message`) are exactly what a real run produces, and
/// getting this wrong settles every foreman run `UNVERIFIED`, so the shape
/// handling is pinned directly instead of only through an end-to-end run.
#[doc(hidden)]
pub fn reviewer_passed_for_tests(payload: &Value, call_id: &str) -> bool {
    reviewer_passed(payload, call_id)
}

/// Whether the boundary payload shows the worker for `call_id` as failed.
///
/// The sibling seam: `worker_failed` decides whether a reviewer PASS may
/// certify the run, and the failure signals a background worker produces
/// (`details.status`, a refusal with no children) are easy to miss with only
/// an end-to-end test.
#[doc(hidden)]
pub fn worker_failed_for_tests(payload: &Value, call_id: &str) -> bool {
    worker_failed(payload, call_id)
}

/// The reviewer line a delivery report derives from a verdict text.
///
/// A test seam: plain-text reviewers put their evidence on an `Evidence:`
/// line after the verdict, and a report that echoes only `"PASS"` makes the
/// evidence clause useless. The JSON verdict shape is exercised by the
/// end-to-end report test; this pins the plain shape.
#[doc(hidden)]
pub fn reviewer_evidence_for_tests(text: &str) -> (bool, String, String) {
    let line = reviewer_evidence(text);
    (line.pass, line.evidence, line.visual)
}

/// The report evidence a settle payload yields: worker order, newest reviewer
/// verdict, and `(command, result)` checks.
#[doc(hidden)]
pub type ReportEvidenceForTests = (Vec<String>, Option<(bool, String)>, Vec<(String, String)>);

/// The report evidence a settle payload yields, as `(worker agent:task
/// order, newest reviewer verdict, checks)`.
///
/// A test seam: the report's ordering and verdict selection read the
/// transcript projection directly, and both the parallel-call order and the
/// "newest reviewer wins" rule are easy to regress without an end-to-end run.
/// Checks are returned as `(command, result)` pairs.
#[doc(hidden)]
pub fn report_evidence_for_tests(
    payload: &Value,
    commands: &[String],
    baseline: Option<&[u64]>,
) -> ReportEvidenceForTests {
    let collected = collect_report_evidence(payload, commands, baseline);
    (
        collected
            .workers
            .iter()
            .map(|worker| format!("{}:{}", worker.agent, worker.task))
            .collect(),
        collected
            .reviewer
            .map(|reviewer| (reviewer.pass, reviewer.evidence)),
        collected
            .checks
            .iter()
            .map(|check| (check.command.clone(), check.result.clone()))
            .collect(),
    )
}

pub(crate) use journal::decide_approval_for_session;

/// Begin a detached foreman run: set the sidecar AND the journal to a fresh
/// foreman state. The journal takes precedence on restore, so writing only the
/// sidecar would silently drop CLI flags on sessions that already have one.
pub fn start_foreman_session(session_path: &Path, settings: ModeSettings) -> std::io::Result<()> {
    let sidecar = sidecar_path_for(session_path);
    persist_mode_path(&sidecar, ModeId::new(FOREMAN_LABEL), settings);
    let state = JournalState {
        mode: ModeId::new(FOREMAN_LABEL),
        phase: Phase::Planning,
        settings,
        ..JournalState::default()
    };
    match journal::ForemanJournal::open(session_path) {
        Ok(mut journal) => journal.write_snapshot(&state, true),
        Err(error) => Err(error),
    }
}

/// Rewrite the mode sidecar to normal after an approved plan, so the detached
/// execution child starts with the normal (full) tool surface.
pub fn mark_normal_after_plan(session_path: &Path) {
    let settings = journal::read_state(session_path)
        .map(|state| state.settings)
        .unwrap_or_default();
    let sidecar = sidecar_path_for(session_path);
    persist_mode_path(&sidecar, ModeId::normal(), settings);
}

/// Read a session journal for the detached CLI.
pub fn read_journal_state(session_path: &Path) -> Option<JournalState> {
    journal::read_state(session_path)
}

/// How the user decided the plan approval `id`, as the journal recorded it.
///
/// `"approved"` / `"denied"` for a decided record, `"completed"` when the
/// approved plan's verification contract was satisfied and retired (the
/// durable `ContractCompleted` marker), `None` when the journal has no record
/// of that id at all (a legacy sidecar, or a decision another process made).
/// Callers must treat `None` as "unknown", never as approval: the sidecar's
/// `approval` field is written at submission, so it cannot tell a rejection
/// from an acceptance.
///
/// Shared by the mode host and the plan plugin so both surfaces read one
/// source; the plan plugin is a separate crate consumer of the engine, so this
/// lives here rather than in `pir-builtin-mode`.
pub fn plan_decision(session_path: &Path, id: &str) -> Option<&'static str> {
    let state = read_journal_state(session_path)?;
    plan_decision_in(&state, id)
}

/// [`plan_decision`] against an already-read journal state.
///
/// Exists for callers that also need other facts from the same read: two
/// separate `read_state` calls can straddle a snapshot rewrite and disagree
/// about the same journal.
pub fn plan_decision_in(state: &JournalState, id: &str) -> Option<&'static str> {
    let record = state
        .approvals
        .iter()
        .find(|record| record.id == id && record.kind == ApprovalKind::Plan)?;
    match record.state {
        ApprovalState::Approved => {
            // Approved + verification passed + no active contract is the one
            // completed shape. `verification_passed_id` outlives the contract
            // as an audit marker, so it is checked together with
            // `active_contract`; a re-armed contract resets it anyway.
            if state.active_contract.is_none()
                && state.verification_passed_id.as_deref() == Some(id)
            {
                Some("completed")
            } else {
                Some("approved")
            }
        }
        ApprovalState::Denied => Some("denied"),
        ApprovalState::Expired => Some("expired"),
        ApprovalState::Requested => None,
    }
}

/// `builtin:mode` name (the `builtin:` prefix is added by [`PluginInfo`]).
pub use pir_builtin_mode::PLUGIN_NAME;
/// The slash command. It is never registered as a tool, so the model cannot
/// enter or leave a mode on its own.
pub const COMMAND_NAME: &str = "mode";
/// Declared-check management (`/check`): inspect, replace, or clear the
/// verification command a `--check` flag persisted. Not model-visible.
pub const CHECK_COMMAND_NAME: &str = "check";
/// Settings command (`/foreman`). Also not model-visible.
pub const FOREMAN_COMMAND_NAME: &str = "foreman";
/// Approval queue command (`/approvals`).
pub const APPROVALS_COMMAND_NAME: &str = "approvals";
/// Footer status key for the pending-approval count.
pub const APPROVALS_STATUS_KEY: &str = "foreman_approvals";
/// The chord that opens the foreman panel. No upstream meaning; `ctrl+shift+a`
/// (subagent run list), `ctrl+shift+s` (agent view) and `ctrl+shift+t` (todo
/// dock) are taken, `ctrl+t` is thinking, and the alt-screen search chords are
/// the host's own.
pub const FOREMAN_PANEL_SHORTCUT: &str = "ctrl+shift+m";

/// Widget key for the dedicated foreman status band (mode · activity · the
/// key that opens the full panel). Factory text under the editor: the footer
/// already carries `MODE:`/`PHASE:`/`APPROVALS:` as generic statuses, so this is
/// the mode-specific row a user reads at a glance — it says what the mode is
/// *doing*, not what it is configured to do.
pub const FOREMAN_BAND_WIDGET_KEY: &str = "foreman_band";
/// Footer status key for the mode badge.
pub const STATUS_KEY: &str = "mode";
/// Footer status key for the mode phase.
pub const PHASE_STATUS_KEY: &str = "mode_phase";
/// Status cell carrying a post-hoc verification note ("verified only after
/// workspace writes"). A UI-less host (`pir print`) reads it where `notify`
/// would have been dropped.
pub const VERIFICATION_NOTE_STATUS_KEY: &str = "mode_verification_note";
/// The mode label the `foreman` builtin defines. Used only by the detached CLI
/// bootstrap (`start_foreman_session`) — the live path reads the registry.
pub const FOREMAN_LABEL: &str = "foreman";
/// Custom-message type used by the settle gate continuation.
pub const GATE_CUSTOM_TYPE: &str = "foreman_gate";
/// Maximum settle-gate continuations for one worker generation.
pub const MAX_GATE_NUDGES: u32 = 3;
/// Sidecar suffix appended to the session file path.
const MODE_SIDECAR_SUFFIX: &str = ".mode.json";

/// The settle-gate instruction. It is a custom message, so it projects as a
/// model-facing user turn and stays visible in the transcript.
pub const GATE_MESSAGE: &str = "FOREMAN GATE: the latest worker has not passed an independent reviewer. Call the `subagent` tool with agent \"reviewer\". For a runnable deliverable, pass its path, working directory, an authorized smoke command, and the expected startup and first execution cycle. If no safe command is available, report the blocker rather than accepting syntax-only evidence. The reviewer must reply with a JSON object on its first line, {\"verdict\":\"PASS\"|\"FAIL\",\"evidence\":\"...\"}; a plain PASS or FAIL first line is also accepted. If it fails, delegate the fixes with a worker and re-run the reviewer before finishing.";

/// The gate-cap warning: the run may settle, but it is no longer described as
/// verified.
pub const UNVERIFIED_MESSAGE: &str = "FOREMAN UNVERIFIED: the reviewer gate reached its 3-nudge limit. The run may finish, but the result has not been independently verified. Next: send a new message to rework it with a fresh reviewer budget (a new worker delegation resets the gate), or switch to /mode normal to accept the result unverified.";

/// Custom-message type for the plan execution-contract verification gate.
pub const VERIFICATION_GATE_CUSTOM_TYPE: &str = "verification_gate";
/// Custom-message type the delivery report may be persisted under.
pub const REPORT_CUSTOM_TYPE: &str = "foreman_report";
/// Model-facing nudge when an approved plan has no successful verification tool
/// result yet. Domain-neutral: it asks for a real command, not a specific check.
pub const VERIFICATION_GATE_MESSAGE: &str = "EXECUTION CONTRACT: the approved plan is not verified yet. Run a real verification command with the available tools and confirm it succeeded (zero exit status) before reporting done. Reasoning or claiming 'verified' does not count; a successful tool result is required. Fix any failure and run it again.";
/// Cap-warning for the contract verification gate.
pub const VERIFICATION_UNVERIFIED_MESSAGE: &str = "EXECUTION CONTRACT UNVERIFIED: the verification gate reached its 3-nudge limit. The run may finish, but the approved plan's verification criteria were not confirmed by a tool result. Next: run one of the approved verification commands; a success still retires the contract. If it cannot pass, send a new message describing the remaining failure.";

/// Model-facing nudge for a DECLARED check (`--check`), which has no plan
/// behind it. The plan wording ("the approved plan is not verified") sent the
/// model looking for an approval that never happened; on a one-shot print run
/// that is the whole difference between "the check failed" and "someone
/// approved a plan I have to honour".
pub const DECLARED_CHECK_GATE_MESSAGE: &str = "DECLARED CHECK: the command below has not succeeded yet in this run. Run it EXACTLY as written with a shell tool and confirm a zero exit status before reporting done. A pre-approval run of the same command does NOT count as evidence; only a result produced now does. If it fails, fix the WORK you were asked to do — do not create or edit files just to make the check pass. Reasoning or claiming 'verified' does not substitute for a successful tool result.";
/// Cap-warning for a DECLARED check's gate.
pub const DECLARED_CHECK_UNVERIFIED_MESSAGE: &str = "DECLARED CHECK UNVERIFIED: the gate reached its 3-nudge limit. The run may finish, but this invocation's declared check never produced a successful result, so the output is the model's claim and not a verified run. Next: run the declared command exactly as written; a success still retires the gate.";

/// Model-facing nudge when the latest worker failed or was aborted.
pub const WORKER_FAILURE_GATE_MESSAGE: &str = "FOREMAN GATE: the latest worker call failed or was aborted (error, non-zero exit, or stderr). A reviewer cannot pass failed work. Delegate a concrete fix to a worker, confirm it succeeds, then run the reviewer again before finishing.";

/// Direct tools a foreman/plan session may call. Everything else is blocked at
/// the `tool_call` seam and removed from the model-facing declarations.
///
/// The allowlist and the plan/reviewer child sets are owned by the engine-free
/// crate (they are the delegation contract); re-exported here.
pub use pir_builtin_mode::{
    FOREMAN_ALLOWED_TOOLS, PLAN_ALLOWED_TOOLS, PLAN_CHILD_TOOLS, REVIEWER_CHILD_TOOLS,
};

/// Whether `name` is a tool this build ships rather than one an extension or
/// the user installed.
///
/// A lane narrows the *default* declaration, so a name it does not recognise
/// must keep its declaration: hiding somebody's installed tool because a
/// heuristic did not predict it is the "crippled by default" failure, and the
/// lane cannot know about tools it has never seen.
///
/// The list is the union of the core tools, the foreman allowlist, the lane
/// sets, and the builtins that declare themselves — every name whose absence
/// from a lane set is a decision rather than an oversight.
fn is_standard_tool(name: &str) -> bool {
    if crate::coding_agent::tools::CORE_TOOL_NAMES.contains(&name)
        || FOREMAN_ALLOWED_TOOLS.contains(&name)
        || PLAN_ALLOWED_TOOLS.contains(&name)
        || pir_builtin_mode::SMALL_LANE_TOOLS.contains(&name)
        || pir_builtin_mode::MEDIUM_LANE_TOOLS.contains(&name)
    {
        return true;
    }
    // Every builtin that registers a tool names it in its own crate; a
    // trimmed build does not ship the ones whose feature is off.
    #[cfg(feature = "subagent")]
    if name == pir_builtin_subagent::PLUGIN_NAME {
        return true;
    }
    #[cfg(feature = "todo")]
    if name == pir_builtin_todo::TOOL_NAME {
        return true;
    }
    #[cfg(feature = "memory")]
    if name == pir_builtin_memory::TOOL_NAME {
        return true;
    }
    #[cfg(feature = "extensions")]
    if name == pir_builtin_codemode::CODEMODE_TOOL_NAME {
        return true;
    }
    #[cfg(feature = "tool-search")]
    if name == pir_builtin_tool_search::TOOL_SEARCH_TOOL_NAME {
        return true;
    }
    false
}

/// Task sizing (D2a) lives in the engine-free crate: it is a pure function of
/// the prompt and the workspace, so it can be regression-tested without a
/// session. The size → lane mapping lives here, because this is the only crate
/// that sees both the sizer and the mode state — and the mode plugin is the
/// only owner of the lane vocabulary (§2.1 of the 0.3.4 plan).
use pir_builtin_mode::size;

const BUSY_MESSAGE: &str =
    "Cannot switch mode while a run is in progress; finish it, abort it, or use /mode normal --force.";

/// Cached plan sidecar read: `(path, (mtime, len), file)`.
type PlanCacheEntry = (
    PathBuf,
    (Option<std::time::SystemTime>, u64),
    Option<pir_builtin_mode::PlanFile>,
);

/// The `/mode` usage line, built from the modes this host actually loaded.
///
/// Hardcoding `foreman | plan` here would have made the engine the authority
/// on which modes exist, which is exactly what the registry removes: a host
/// with only `builtin:plan` must not advertise foreman, and a plugin's own
/// label must appear without an engine change.
fn mode_usage(state: &ModeState) -> String {
    let labels = state.mode_labels();
    if labels.is_empty() {
        return "Usage: /mode normal | /mode auto [--force] | /mode --json".to_owned();
    }
    // `normal` and `auto` are not definitions, so they are never in `labels`;
    // appending them unconditionally is what produced `… normal | normal |`.
    let named: Vec<&str> = labels
        .iter()
        .map(String::as_str)
        .filter(|label| *label != "normal")
        .collect();
    let mut usage = String::from("Usage: /mode normal");
    for label in &named {
        usage.push_str(" | /mode ");
        usage.push_str(label);
    }
    usage.push_str(" | /mode auto [--force] | /mode --json");
    usage
}
// `Mode` / `Phase` are the host-neutral state labels; the single definition
// lives in the engine-free `pir-builtin-mode` crate.
pub use pir_builtin_mode::{ModeId, Phase};

/// Per-plugin mode state. The parent session and each worker child session get
/// their own `ModePlugin` instance, so the state is naturally session-local.
struct ModeState {
    /// The active mode, by label. A lock rather than an `AtomicU8`: the label
    /// space is open now (a plugin defines its mode), so there is no
    /// discriminant to pack into a byte.
    mode: RwLock<ModeId>,
    /// Every mode definition this host loaded, snapshotted when the context
    /// binds. Read on the hot paths (`tool_call`, `before_agent_start`) where a
    /// service downcast per event would be pure overhead.
    mode_definitions: RwLock<
        std::collections::BTreeMap<
            std::sync::Arc<str>,
            crate::plugins::mode_registry::ModeDefinition,
        >,
    >,
    phase: AtomicU8,
    context: RwLock<Option<PluginContext>>,
    /// Session identity currently bound; a rebind to another session must
    /// reload that session's persisted mode instead of carrying the old one.
    session_id: RwLock<Option<String>>,
    session_path: RwLock<Option<PathBuf>>,
    /// Increments for every non-reviewer `subagent` call; a new worker makes
    /// any earlier reviewer verdict stale.
    worker_generation: AtomicU32,
    /// The `toolCallId` of the latest worker (non-reviewer) `subagent` call,
    /// used to detect a failed/aborted worker at the settle gate.
    last_worker_call_id: RwLock<Option<String>>,
    /// The `toolCallId` of the latest reviewer `subagent` call.
    last_reviewer_call_id: RwLock<Option<String>>,
    /// Settle-gate continuations already injected for this worker generation.
    gate_nudges: AtomicU32,
    /// Whether the current `Phase::Unverified` has already been counted as a
    /// failed task in the D2b sidecar.
    ///
    /// `set_phase` de-duplicates identical phases, so the *phase* alone cannot
    /// tell a fresh UNVERIFIED from one already counted across several
    /// `before_agent_start` boundaries. This flag is the ledger that prevents
    /// double-counting, and it starts `true` because a session begins Idle.
    unverified_counted: AtomicBool,
    /// The worker generation whose reviewer already returned PASS. Persisted
    /// so a resumed session does not re-gate an already verified worker.
    review_passed_generation: RwLock<Option<u32>>,
    settings: RwLock<ModeSettings>,
    approvals: RwLock<Vec<ApprovalRecord>>,
    /// Approval ids whose worker delegation was approved and may pass once
    /// without prompting again. Bound to specific requests so approving A can
    /// never admit a different task B; approve-all can grant several at once.
    /// Persisted for detached round-trips.
    allow_next_worker_ids: RwLock<HashSet<String>>,
    /// The plan text submitted by `submit_plan` in plan mode.
    submitted_plan: RwLock<Option<String>>,
    /// The approved plan's execution contract, carried into Normal mode.
    active_contract: RwLock<Option<ExecutionContract>>,
    /// Approval id whose verification evidence passed. Audit-only once the
    /// one-shot contract is retired.
    verification_passed_id: RwLock<Option<String>>,
    /// Tool-call id whose successful result completed the contract.
    verified_call: RwLock<Option<String>>,
    /// Cached plan sidecar read: `(path, (mtime, len), file)` for the band and
    /// panel snapshots, so a worker progress tick does not re-read disk.
    plan_cache: RwLock<Option<PlanCacheEntry>>,
    /// The band's latest snapshot, shared with the registered
    /// [`ForemanBandWidget`] so it re-renders at the host's real width without
    /// the plugin having to reach an `Arc<Self>`.
    band_snapshot: Arc<RwLock<panel::ForemanSnapshot>>,
    /// Whether the band widget is currently registered with the host, so an
    /// unchanged status refresh does not re-register (and invalidate the
    /// host's cached render) on every call.
    band_registered: AtomicBool,
    /// One-shot note announcing a mode transition on the next turn. A
    /// probabilistic model must be told the rules changed; swapping the
    /// system-prompt section alone leaves the old instructions in history.
    pending_transition: RwLock<Option<String>>,
    /// Declared verification commands for this session (`--check`, or the task
    /// record's checks once B lands). Separate from `settings` because
    /// `ModeSettings` is `Copy` and travels through the foreman routing paths;
    /// this is per-session data, not a mode preference.
    declared_checks: RwLock<Vec<String>>,
    /// Where [`Self::declared_checks`] came from (D3-medium), so a lane can
    /// record which guarantee it armed. Kept beside the checks rather than
    /// inside them because it describes the whole set, not one command.
    check_source: RwLock<CheckSource>,
    /// The lane auto-selection chose, and why, for the task ledger. `None`
    /// means no lane has been chosen yet (or auto-selection is off).
    chosen_lane: RwLock<Option<LaneChoice>>,
    /// Set once the user types `/mode …` in this session. From then on auto
    /// selection never overrides them: an explicit instruction outranks a
    /// heuristic, and silently re-routing a user who asked for foreman would
    /// be the worst kind of clever.
    user_chose_mode: AtomicBool,
    /// The todo widget's counts, pushed by the todo builtin on
    /// `TODOS_PROGRESS_CHANNEL`. `None` until a report arrives (or when the
    /// todo builtin is not loaded); the normal band and session panel render
    /// it as `todos x/y`.
    todo_progress: RwLock<Option<panel::TodoLine>>,
    /// The tool currently executing, reported by `tool_execution_start` /
    /// `tool_execution_end`. The normal band shows `running <tool>` so a long
    /// command has a name even after the editor border scrolls away. Paired
    /// with the call id so an out-of-order end only clears its own call.
    running_tool: RwLock<Option<(String, String)>>,
    /// Live worker runs, pushed by the subagent builtin's activity board over
    /// `subagents_progress`. The band and the panel render them as the
    /// per-worker progress rows.
    workers: RwLock<Vec<panel::WorkerLine>>,
    /// Main-agent usage accumulated since the mode was entered, from each
    /// assistant `message_end`.
    main_usage: RwLock<journal::MainUsage>,
    /// The last delivery report text (also journaled), for `/foreman report`.
    last_report: RwLock<Option<String>>,
    /// The panel's one-line `Last delivery:` view of the last report.
    last_report_line: RwLock<Option<panel::ReportLine>>,
    /// Worker generation and verdict whose delivery report has already been
    /// emitted, so repeated settles of the same generation never duplicate it
    /// while a later verdict for the same generation (UNVERIFIED, then a
    /// re-review PASS) still reports.
    report_generation: RwLock<Option<(u32, delivery_report::Verdict)>>,
    journal: RwLock<Option<journal::ForemanJournal>>,
}

/// Which lane a task was routed to, and the reason recorded for it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LaneChoice {
    pub size: size::TaskSize,
    pub mode: ModeId,
    /// The `TaskSize::reason` text, kept as data so a wrong guess is visible.
    pub reason: &'static str,
    /// Where the lane's verification comes from (D3-medium).
    ///
    /// Small and Medium are both `normal` with a declared-check floor, so the
    /// lane's *name* does not say which guarantee is armed. This field does:
    /// a Medium lane armed from a planned task's checks is a different promise
    /// than one armed from a `--check` line, and the ledger has to record
    /// which one a run got.
    pub check_source: CheckSource,
}

/// Where a `normal` lane's verification commands came from.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CheckSource {
    /// The lane declares none: it runs exactly as it would without D1.
    None,
    /// The `--check` flag, persisted per session (Small's producer).
    Flag,
    /// A planned task's `CheckSpec`s (Medium's producer).
    ///
    /// This is what makes Medium stronger than Small: the checks were written
    /// for *this* task, and they must pass before the run reports success.
    PlannedTask,
}

impl CheckSource {
    fn as_str(self) -> &'static str {
        match self {
            Self::None => "none",
            Self::Flag => "flag",
            Self::PlannedTask => "planned_task",
        }
    }

    fn from_str(value: &str) -> Self {
        match value {
            "planned_task" => Self::PlannedTask,
            "flag" => Self::Flag,
            _ => Self::None,
        }
    }
}

impl LaneChoice {
    /// The lane's name for the ledger. Named separately from `Mode` because
    /// Small and Medium are both `normal` with different check producers, so
    /// the label has to say which guarantee is armed.
    pub fn label(&self) -> &'static str {
        self.size.label()
    }
}

/// Why a large task could not take the foreman lane on this host.
///
/// The lane still runs — it is demoted to `normal` plus D1's floor — because
/// both causes are host configuration, not task properties, and refusing to
/// run would be a worse answer than a weaker guarantee.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ForemanUnavailable {
    /// Every worker delegation would queue a human decision, and a
    /// non-interactive run has nobody to make it.
    ManualApprovals,
    /// The host is a one-shot `pir print` run: no terminal, no follow-up turn,
    /// nobody to answer the reviewer gate. It keeps the declared-check floor
    /// instead. Keyed on [`ExtensionMode::Print`](crate::plugins::services::ExtensionMode::Print),
    /// not on `has_ui` — an embedded SDK session also has no UI yet can act on
    /// a worker transcript, and must keep the lane.
    HeadlessHost,
    /// The host's active tool set has no `subagent`, so foreman would block
    /// every mutation with no way to delegate it.
    NoSubagentTool,
}

impl ForemanUnavailable {
    fn reason(self) -> &'static str {
        match self {
            Self::ManualApprovals => {
                "foreman needs manual worker approvals, which an unattended run cannot decide"
            }
            Self::HeadlessHost => {
                "this is a one-shot print run, so no reviewer gate can be answered"
            }
            Self::NoSubagentTool => "the subagent tool is not active, so foreman cannot delegate",
        }
    }
}

/// One line naming the lane and why. Rides the turn as a custom message so the
/// model knows which guarantee is armed — a wrong guess must be visible to the
/// user *and* to the model that has to work inside it.
fn lane_summary(choice: &LaneChoice, demoted: Option<ForemanUnavailable>) -> String {
    let lane = choice.label();
    let mode = choice.mode.label();
    match demoted {
        Some(why) => format!(
            "Task lane: {lane} -> {mode} (demoted from foreman: {}). Reason: {}.",
            why.reason(),
            choice.reason
        ),
        None => format!("Task lane: {lane} -> {mode}. Reason: {}.", choice.reason),
    }
}

impl ModeState {
    fn new() -> Self {
        Self {
            mode: RwLock::new(ModeId::normal()),
            mode_definitions: RwLock::new(std::collections::BTreeMap::new()),
            phase: AtomicU8::new(Phase::Idle as u8),
            context: RwLock::new(None),
            session_id: RwLock::new(None),
            session_path: RwLock::new(None),
            worker_generation: AtomicU32::new(0),
            last_worker_call_id: RwLock::new(None),
            last_reviewer_call_id: RwLock::new(None),
            gate_nudges: AtomicU32::new(0),
            unverified_counted: AtomicBool::new(true),
            review_passed_generation: RwLock::new(None),
            settings: RwLock::new(ModeSettings::default()),
            approvals: RwLock::new(Vec::new()),
            allow_next_worker_ids: RwLock::new(HashSet::new()),
            submitted_plan: RwLock::new(None),
            active_contract: RwLock::new(None),
            verification_passed_id: RwLock::new(None),
            verified_call: RwLock::new(None),
            band_snapshot: Arc::new(RwLock::new(panel::ForemanSnapshot::default())),
            band_registered: AtomicBool::new(false),
            pending_transition: RwLock::new(None),
            declared_checks: RwLock::new(Vec::new()),
            check_source: RwLock::new(CheckSource::None),
            chosen_lane: RwLock::new(None),
            user_chose_mode: AtomicBool::new(false),
            todo_progress: RwLock::new(None),
            running_tool: RwLock::new(None),
            workers: RwLock::new(Vec::new()),
            main_usage: RwLock::new(journal::MainUsage::default()),
            last_report: RwLock::new(None),
            last_report_line: RwLock::new(None),
            report_generation: RwLock::new(None),
            plan_cache: RwLock::new(None),
            journal: RwLock::new(None),
        }
    }

    fn mode(&self) -> ModeId {
        self.mode
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
    }

    fn set_mode(&self, mode: ModeId) {
        let changed = {
            let mut guard = self
                .mode
                .write()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if *guard == mode {
                false
            } else {
                *guard = mode;
                true
            }
        };
        if changed {
            // The band names the mode, and a foreman↔plan switch keeps the
            // same PLANNING phase, so `set_phase`'s change check alone would
            // leave the band on the old label. Repaint here.
            self.refresh_status();
        }
    }

    /// The definition for the active mode, when a loaded plugin contributed
    /// one. `None` is the baseline, which restricts nothing.
    fn active_definition(&self) -> Option<crate::plugins::mode_registry::ModeDefinition> {
        let label = self.mode();
        self.definition(label.label())
    }

    /// The definition for `label`, cloned out of the snapshot so callers do not
    /// hold a lock across a tool gate.
    fn definition(&self, label: &str) -> Option<crate::plugins::mode_registry::ModeDefinition> {
        self.mode_definitions
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .get(label)
            .cloned()
    }

    /// The verification guarantee a mode promises, if any.
    ///
    /// 0 is "no extra guarantee", 1 is "an independent reviewer gates the
    /// result". Only a mode whose definition installs a settle handler makes a
    /// promise a lane could lose, so the number is derived from that flag
    /// rather than from a label: a plugin that gates its own work gets the same
    /// protection the built-in foreman has.
    fn lane_guarantee(&self, mode: &ModeId) -> Option<u8> {
        if mode.is_normal() {
            return None;
        }
        let definition = self.definition(mode.label())?;
        Some(u8::from(definition.wants_settle_handler))
    }

    /// The mode with the strongest guarantee this host defines.
    ///
    /// Later definitions win a tie, so a plugin that registers after a builtin
    /// can offer a stronger lane without the engine naming it.
    fn strongest_mode(&self) -> Option<ModeId> {
        let mut best: Option<(u8, ModeId)> = None;
        for label in self.mode_labels() {
            let Some(definition) = self.definition(&label) else {
                continue;
            };
            let strength = u8::from(definition.wants_settle_handler);
            if strength == 0 {
                continue;
            }
            if best
                .as_ref()
                .is_none_or(|(current, _)| strength >= *current)
            {
                best = Some((strength, ModeId::new(label)));
            }
        }
        best.map(|(_, mode)| mode)
    }

    /// Write `<session>.plan.json` for a submission.
    ///
    /// A session without a file has nowhere to put it; the journal still has
    /// the plan, so this is a missing convenience rather than a failure.
    fn write_plan_file(
        &self,
        plan: &str,
        verification: Option<&Verification>,
        tasks: &[pir_builtin_mode::PlanTask],
        approval: Option<&str>,
    ) {
        let Some(path) = self.plan_file_path() else {
            return;
        };
        let file = pir_builtin_mode::PlanFile::submitted(
            plan,
            verification
                .map(|verification| verification.commands().to_vec())
                .unwrap_or_default(),
            tasks.to_vec(),
            approval.map(str::to_owned),
        );
        if let Err(error) = file.write(&path) {
            crate::ext_diag!(
                "[mode] failed to write plan file {}: {error}",
                path.display()
            );
        }
        self.invalidate_plan_cache();
    }

    /// `<session>.plan.json`, when this session has a transcript path.
    fn plan_file_path(&self) -> Option<PathBuf> {
        self.session_path
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .as_ref()
            .map(|path| pir_builtin_mode::plan_path(path))
    }

    /// Read the plan sidecar with a small (path, mtime, len) cache.
    ///
    /// The band refreshes on every worker progress tick and the panel re-reads
    /// its snapshot on every frame; neither should hit the filesystem for the
    /// same unchanged plan file. The mtime + length pair invalidates on any
    /// rewrite (submission, revision, approval id); a freshly written file
    /// with the same length and same coarse mtime is the one miss the panel's
    /// own explicit re-read after submit/revise/approve covers via
    /// [`Self::invalidate_plan_cache`].
    fn read_plan_file_cached(
        &self,
        path: &Path,
    ) -> std::io::Result<Option<pir_builtin_mode::PlanFile>> {
        let meta = match std::fs::metadata(path) {
            Ok(meta) => Some((meta.modified().ok(), meta.len())),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => None,
            Err(error) => return Err(error),
        };
        let Some(key) = meta else {
            *self
                .plan_cache
                .write()
                .unwrap_or_else(std::sync::PoisonError::into_inner) = None;
            return Ok(None);
        };
        if let Some((cached_path, cached_key, file)) = self
            .plan_cache
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .as_ref()
        {
            if cached_path == path && *cached_key == key {
                return Ok(file.clone());
            }
        }
        let file = pir_builtin_mode::PlanFile::read(path)?;
        *self
            .plan_cache
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner) =
            Some((path.to_path_buf(), key, file.clone()));
        Ok(file)
    }

    fn invalidate_plan_cache(&self) {
        *self
            .plan_cache
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = None;
    }

    /// The plan of record as display data, read from the sidecar.
    ///
    /// Reads the file rather than the in-memory submission so the panel and the
    /// execution contract agree with what a resumed process would see.
    ///
    /// A plan-mode session without a sidecar still yields a view: the panel
    /// then says "none submitted yet" instead of silently dropping its plan
    /// section, which made an empty plan mode look like a normal session.
    fn plan_view(&self) -> Option<panel::PlanView> {
        let path = self.plan_file_path()?;
        let file = match self.read_plan_file_cached(&path) {
            Ok(file) => file,
            Err(error) => {
                // Surface the read failure instead of pretending no plan
                // exists. The path stays visible so the user can inspect it.
                return Some(panel::PlanView {
                    path: format!("{} (unreadable: {error})", path.display()),
                    ..panel::PlanView::default()
                });
            }
        };
        let Some(file) = file else {
            // No sidecar: still in plan mode before the first submission.
            if self
                .active_definition()
                .is_some_and(|definition| definition.accepts_plans)
            {
                return Some(panel::PlanView {
                    path: path.display().to_string(),
                    ..panel::PlanView::default()
                });
            }
            return None;
        };
        // `file.approval` is the decision id written at submission, so it
        // cannot say whether anyone decided. The live queue can: a plan-kind
        // record still pending is the only "awaiting" there is.
        // Only *this* plan's record matters. A superseded submission leaves its
        // own `Requested` record in the queue (a revision produces a new id), and
        // testing "any plan record is pending" made an approved plan read as
        // `awaiting approval` for as long as the stale request lived — up to the
        // 24 h expiry.
        let awaiting = file.approval.as_deref().is_some_and(|id| {
            self.approvals
                .read()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .iter()
                .any(|record| {
                    record.kind == ApprovalKind::Plan && record.id == id && record.is_pending()
                })
        });
        // The sidecar keeps the submission-time id, so the *decision* has to
        // come from the journal: a deny clears the in-memory submission and
        // never rewrites the file, and reading "id present, nothing queued" as
        // approval rendered a rejected plan as `approval p1`.
        let decision = {
            let session_path = self
                .session_path
                .read()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .clone();
            file.approval
                .as_deref()
                .zip(session_path.as_deref())
                .and_then(|(id, session_path)| plan_decision(session_path, id))
                .filter(|decision| *decision != "expired")
        };
        Some(panel::PlanView {
            path: path.display().to_string(),
            // The mode panel and the band only count steps and read the
            // verdict; the plan panel owns the prose. Cloning it here would
            // put the whole plan into every status refresh and widget datum.
            body: String::new(),
            submitted: !file.plan.trim().is_empty() || !file.tasks.is_empty(),
            tasks: file
                .tasks
                .iter()
                .map(|task| panel::PlanTaskLine {
                    id: task.id,
                    subject: task.subject.clone(),
                    status: task.status.label().to_owned(),
                })
                .collect(),
            approval: file.approval,
            awaiting,
            decision: decision.map(str::to_owned),
            verification: file.verification,
        })
    }

    /// Whether `label` is a mode this host can enter.
    ///
    /// The baseline always resolves; anything else needs a definition. A
    /// persisted label whose plugin is not loaded must be refused rather than
    /// entered in a mode nobody governs.
    fn knows_mode(&self, label: &str) -> bool {
        label == pir_builtin_mode::NORMAL_LABEL || self.definition(label).is_some()
    }

    /// Every mode this host loaded, in registration order (the baseline is not
    /// listed: it is the absence of a definition).
    ///
    /// The definitions map is a `BTreeMap` for deterministic lookup, so its
    /// key order is alphabetical; the registry's insertion order is carried
    /// separately and restored here. Falling back to the map order for a
    /// label the registry no longer has keeps a reloaded-away mode visible
    /// until `refresh_mode_definitions` drops it.
    fn mode_labels(&self) -> Vec<String> {
        let definitions = self
            .mode_definitions
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let mut labels: Vec<String> = self
            .context
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .as_ref()
            .and_then(|context| context.modes())
            .map(|service| service.labels())
            .unwrap_or_default();
        for label in definitions.keys() {
            if !labels.iter().any(|known| known == label.as_ref()) {
                labels.push(label.to_string());
            }
        }
        labels
    }

    /// Refresh the snapshot from the bound context.
    ///
    /// Called on bind and on `/reload`: the registry is derived from the
    /// plugin list, so it changes exactly when the plugin list does.
    fn refresh_mode_definitions(&self) {
        let definitions = self
            .context
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .as_ref()
            .and_then(|context| context.modes_arc())
            .and_then(|service| {
                service
                    .as_any()
                    .downcast_ref::<crate::plugins::mode_registry::ModeRegistry>()
                    .map(|registry| registry.snapshot())
            })
            .unwrap_or_default();
        *self
            .mode_definitions
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = definitions;
        // A mode whose definition disappeared (its plugin was dropped by a
        // reload) must not stay active: fall back to the baseline the way an
        // unknown persisted label does.
        let current = self.mode();
        if !current.is_normal() && self.definition(current.label()).is_none() {
            self.set_mode_silent(ModeId::normal());
        }
    }

    /// Set the mode without publishing a refresh.
    ///
    /// Bulk restores (`restore_journal`) assign several fields in sequence and
    /// publish once at the end. A refresh in the middle would render the band
    /// from a half-restored state — most visibly an approval queue the journal
    /// has not been loaded into yet.
    fn set_mode_silent(&self, mode: ModeId) {
        *self
            .mode
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = mode;
    }

    /// [`Self::set_phase`] without the repaint, for bulk restores.
    fn set_phase_silent(&self, phase: Phase) {
        self.phase.store(phase as u8, Ordering::SeqCst);
    }

    fn phase(&self) -> Phase {
        Phase::from_u8(self.phase.load(Ordering::SeqCst))
    }

    /// Set the advisory phase and repaint the footer when it changed.
    fn set_phase(&self, phase: Phase) {
        if self.phase.swap(phase as u8, Ordering::SeqCst) != phase as u8 {
            self.refresh_status();
        }
    }

    fn settings(&self) -> ModeSettings {
        *self
            .settings
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    fn set_settings(&self, settings: ModeSettings) {
        *self
            .settings
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = settings;
    }

    fn approvals(&self) -> Vec<ApprovalRecord> {
        self.approvals
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
    }

    fn pending_approvals(&self) -> Vec<ApprovalRecord> {
        self.approvals()
            .into_iter()
            .filter(ApprovalRecord::is_pending)
            .collect()
    }

    fn clear_approvals(&self) {
        self.approvals
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clear();
        *self
            .allow_next_worker_ids
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = HashSet::new();
        self.refresh_approval_status();
    }

    /// Add a requested approval, deduplicating by the stable approval id.
    /// Returns the record id and whether this call created a new request.
    fn request_approval(&self, call: &str, input: &Value) -> (String, bool) {
        let id = approval_id(input);
        let mut approvals = self
            .approvals
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let summary = approval_summary(input);
        if let Some(existing) = approvals.iter_mut().find(|record| record.id == id) {
            if existing.is_pending() {
                return (existing.id.clone(), false);
            }
            // A terminal (denied/approved/expired) request with the same stable
            // id is REOPENED, not deduped: otherwise a denied worker could never
            // be re-requested and the delegation was permanently blocked.
            existing.state = ApprovalState::Requested;
            existing.created_at_ms = now_ms();
            existing.call = call.to_owned();
            existing.summary = summary.clone();
            existing.plan = None;
            existing.kind = ApprovalKind::Worker;
            drop(approvals);
            // Reopening is a fresh authority: the allowance for THIS id must
            // not carry over (other still-valid approvals are untouched).
            self.allow_next_worker_ids
                .write()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .remove(&id);
            self.journal_append(
                JournalEvent::Approval {
                    id: id.clone(),
                    call: call.to_owned(),
                    state: ApprovalState::Requested.label().to_owned(),
                    summary,
                    kind: ApprovalKind::Worker,
                    plan: None,
                    verification: None,
                    tasks: Vec::new(),
                    created_at_ms: now_ms(),
                },
                true,
            );
            self.journal_snapshot(true);
            self.refresh_approval_status();
            return (id, true);
        }
        approvals.push(ApprovalRecord::requested(
            id.clone(),
            call.to_owned(),
            summary.clone(),
        ));
        if approvals.len() > 64 {
            let excess = approvals.len() - 64;
            approvals.drain(0..excess);
        }
        drop(approvals);
        self.journal_append(
            JournalEvent::Approval {
                id: id.clone(),
                call: call.to_owned(),
                state: ApprovalState::Requested.label().to_owned(),
                summary,
                kind: ApprovalKind::Worker,
                plan: None,
                verification: None,
                tasks: Vec::new(),
                created_at_ms: now_ms(),
            },
            true,
        );
        self.refresh_approval_status();
        (id, true)
    }

    fn decide_approval(&self, id: &str, approved: bool) -> Option<ApprovalRecord> {
        // A stale pending request is not decidable. Expire first so TUI and
        // CLI decisions share the same authority check.
        self.expire_stale_approvals();
        let mut approvals = self
            .approvals
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let record = approvals
            .iter_mut()
            .find(|record| record.id == id && record.is_pending())?;
        let state = if approved {
            ApprovalState::Approved
        } else {
            ApprovalState::Denied
        };
        record.state = state;
        let record = record.clone();
        drop(approvals);
        // A decision is the latest authority for THIS id: approve admits that
        // worker once, deny revokes any earlier allowance for it. Other ids
        // already approved stay valid (approve-all can grant several). Plan
        // approvals never touch the worker allowance.
        if record.kind == ApprovalKind::Worker {
            let mut allowance = self
                .allow_next_worker_ids
                .write()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            allowance.remove(&record.id);
            if approved {
                allowance.insert(record.id.clone());
            }
        }
        self.journal_append(
            JournalEvent::Approval {
                id: record.id.clone(),
                call: record.call.clone(),
                state: state.label().to_owned(),
                summary: record.summary.clone(),
                kind: record.kind,
                plan: record.plan.clone(),
                verification: record.verification.clone(),
                tasks: record.tasks.clone(),
                created_at_ms: record.created_at_ms,
            },
            true,
        );
        self.journal_snapshot(true);
        self.refresh_approval_status();
        Some(record)
    }

    /// Submit a plan for approval in plan mode. Returns the stable request id
    /// and whether this is a new request (a re-submission of the same text is
    /// deduped). The full plan is journaled so it survives resume.
    fn submit_plan(
        &self,
        call: &str,
        plan: &str,
        verification: Option<Verification>,
        tasks: Vec<pir_builtin_mode::PlanTask>,
    ) -> (String, bool) {
        let id = plan_approval_id(plan, verification.as_ref());
        *self
            .submitted_plan
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(plan.to_owned());
        // The plan of record is a file, not just a journal line: it is the one
        // artefact that survives compaction, resume and a plugin reload, so it
        // is written at submission time rather than when someone asks for it.
        self.write_plan_file(plan, verification.as_ref(), &tasks, Some(&id));
        let mut approvals = self
            .approvals
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if approvals
            .iter()
            .any(|record| record.id == id && record.is_pending())
        {
            return (id, false);
        }
        let summary = plan_summary(plan);
        approvals.push(
            ApprovalRecord::plan_with_verification(
                id.clone(),
                call.to_owned(),
                summary.clone(),
                plan.to_owned(),
                verification.clone(),
            )
            .with_tasks(tasks.clone()),
        );
        if approvals.len() > 64 {
            let excess = approvals.len() - 64;
            approvals.drain(0..excess);
        }
        drop(approvals);
        self.journal_append(
            JournalEvent::PlanSubmitted {
                id: id.clone(),
                plan: plan.to_owned(),
                verification: verification.clone(),
            },
            true,
        );
        self.journal_append(
            JournalEvent::Approval {
                id: id.clone(),
                call: call.to_owned(),
                state: ApprovalState::Requested.label().to_owned(),
                summary: summary.clone(),
                kind: ApprovalKind::Plan,
                plan: Some(plan.to_owned()),
                verification: verification.clone(),
                tasks: tasks.clone(),
                created_at_ms: now_ms(),
            },
            true,
        );
        // Do NOT snapshot here: the append-only PlanSubmitted/Approval events
        // are the durable record of the submission; a snapshot would fold them
        // away and make "submitted" unobservable to readers/inspection.
        self.refresh_approval_status();
        (id, true)
    }

    /// A plan was revised: clear the submitted copy so it is no longer shown
    /// as the pending plan on resume.
    fn revise_plan(&self) {
        *self
            .submitted_plan
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = None;
        *self
            .active_contract
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = None;
        *self
            .verification_passed_id
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = None;
        *self
            .verified_call
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = None;
        self.journal_append(JournalEvent::PlanRevision, true);
        self.invalidate_plan_cache();
    }

    /// Install the approved plan as the active execution contract in memory.
    /// Callers persist it via the next journal snapshot (`apply_mode` to Normal
    /// snapshots after this, and detached approval snapshots at decision end).
    fn set_active_contract(&self, contract: ExecutionContract) {
        *self
            .verification_passed_id
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = None;
        *self
            .verified_call
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = None;
        *self
            .active_contract
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(contract);
    }

    fn active_contract(&self) -> Option<ExecutionContract> {
        self.active_contract
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
    }

    /// The active contract only when it came from an approved plan.
    ///
    /// `--check` also arms an `ExecutionContract`, but with an empty plan and
    /// no steps. Plan surfaces (`plan_step`, the plan band, the plan panel
    /// section) must not appear for a plain declared-check run.
    fn plan_contract(&self) -> Option<ExecutionContract> {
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
    fn completed_plan_allows_steps(&self) -> bool {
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
    fn plan_step_armed(&self) -> bool {
        self.plan_contract().is_some() || self.completed_plan_allows_steps()
    }

    fn declared_checks(&self) -> Vec<String> {
        self.declared_checks
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
    }

    /// Where the declared checks came from.
    ///
    /// Read at lane selection to record the guarantee in the ledger; the
    /// checks themselves are the same either way.
    fn check_source(&self) -> CheckSource {
        *self
            .check_source
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    fn set_check_source(&self, source: CheckSource) {
        *self
            .check_source
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = source;
    }

    /// Replace the session's declared checks. Empty clears the floor.
    fn set_declared_checks(&self, checks: Vec<String>) {
        *self
            .declared_checks
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = checks;
    }

    fn chosen_lane(&self) -> Option<LaneChoice> {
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
    fn lane_declared_set(&self) -> Option<std::collections::BTreeSet<String>> {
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
    fn leave_chosen_lane(&self) {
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
    fn clear_lane_choice(&self) {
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
            .and_then(|session| session.session_path())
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
    fn note_user_chose_mode(&self) {
        self.user_chose_mode.store(true, Ordering::SeqCst);
    }

    fn user_chose_mode(&self) -> bool {
        self.user_chose_mode.load(Ordering::SeqCst)
    }

    fn clear_user_chose_mode(&self) {
        self.user_chose_mode.store(false, Ordering::SeqCst);
    }

    /// Why a large task cannot take the foreman lane on this host.
    ///
    /// Both answers are properties of the host, not of the task, so they demote
    /// the lane instead of refusing to run: the declared-check floor still
    /// gates the work, it is just a weaker guarantee than an independent
    /// reviewer.
    fn foreman_unavailable(&self, context: &PluginContext) -> Option<ForemanUnavailable> {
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
    fn begin_attempt(&self) {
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
    fn settle_unverified_attempt(&self, context: &PluginContext) -> u32 {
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
    fn escalate_after_failure(&self, context: &PluginContext, failed: u32) -> bool {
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
    fn maybe_choose_lane(
        &self,
        event: &PluginEvent<'_>,
        context: &PluginContext,
    ) -> Option<LaneChoice> {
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
    fn lane_switch_block_reason(&self, target: &ModeId) -> Option<String> {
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
    fn run_in_flight(&self) -> bool {
        self.context()
            .and_then(|context| context.session().map(|session| !session.is_idle()))
            .unwrap_or(false)
    }

    /// Write the chosen lane beside the session, until B1's task record owns it.
    ///
    /// A third sidecar for the same reason `<session>.checks.json` is one: the
    /// mode sidecar is rewritten wholesale on every transition, so a field
    /// stored there would not survive the very switch this lane may cause.
    fn persist_lane(&self, context: &PluginContext, choice: &LaneChoice) {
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
    fn arm_declared_check_floor(&self, context: &PluginContext) -> bool {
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

    /// Take `--check` from the process environment, once.
    ///
    /// The CLI sets `PIR_CHECK` at startup (one process, one invocation),
    /// mirroring `PIR_PERF_PROFILE`. It is **consumed** here rather than read:
    /// a foreman worker is a child session in the same process, and it must
    /// not inherit the parent's check — a worker has its own job and gating it
    /// on the parent's command would stall it three nudges for nothing.
    fn take_declared_checks_from_env() -> Vec<String> {
        let Ok(raw) = std::env::var("PIR_CHECK") else {
            return Vec::new();
        };
        // Consume: later sessions in this process must not see it.
        std::env::remove_var("PIR_CHECK");
        raw.split('\n')
            .map(str::trim)
            .filter(|line| !line.is_empty())
            .map(str::to_owned)
            .collect()
    }

    fn verification_passed_id(&self) -> Option<String> {
        self.verification_passed_id
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
    }

    fn verified_call(&self) -> Option<String> {
        self.verified_call
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
    }

    /// Retire a satisfied one-shot contract. The approval id and call id stay
    /// as audit markers; the plan stops being injected and gated immediately.
    fn complete_contract(&self, approval_id: &str, call: Option<String>) {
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

    fn set_pending_transition(&self, message: String) {
        *self
            .pending_transition
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(message);
    }

    fn take_pending_transition(&self) -> Option<String> {
        self.pending_transition
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .take()
    }

    fn expire_stale_approvals(&self) {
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
    fn take_allow_for(&self, id: &str) -> bool {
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
    fn add_main_usage(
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

    fn main_usage(&self) -> journal::MainUsage {
        *self
            .main_usage
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    fn workers(&self) -> Vec<panel::WorkerLine> {
        self.workers
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
    }

    fn last_report(&self) -> Option<String> {
        self.last_report
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
    }

    fn last_report_line(&self) -> Option<panel::ReportLine> {
        self.last_report_line
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
    }

    /// The session's context usage, when the host reports one.
    fn context_usage(&self) -> (Option<u64>, Option<u64>) {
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
    fn usage_line(&self) -> panel::UsageLine {
        let workers = self.workers();
        let main = self.main_usage();
        let (context_tokens, context_window) = self.context_usage();
        usage_line_from(&workers, main, context_tokens, context_window)
    }

    fn journal_state(&self) -> JournalState {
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

    fn open_journal(&self, context: &PluginContext) {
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

    fn close_journal(&self) {
        *self
            .journal
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = None;
    }

    fn restore_journal(&self, state: JournalState) {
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

    fn refresh_approval_status(&self) {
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
    fn reset_gate(&self) {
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
    fn record_subagent_agents(&self, call_id: Option<&str>, agents: &[String]) {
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
    fn gate_continuation(&self, payload: &Value) -> Option<Value> {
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
    fn foreman_gate_continuation(&self, payload: &Value) -> Option<Value> {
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
    fn contract_gate_continuation(&self, payload: &Value) -> Option<Value> {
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

    /// Shared bounded nudge: one budget, one custom-message draft per boundary,
    /// capped below the host's continuation cap.
    fn gate_nudge(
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
            // The reviewer gate is the foreman mode's promise; a foreman run
            // that exhausted it gets the delivery report with the reason and
            // the next step. `emit_delivery_report` dedupes per (generation,
            // verdict), so a repeated settle or a resumed already-Unverified
            // run does not duplicate it, while a run that never got its report
            // (e.g. the process died between the phase write and the report)
            // still emits it here.
            if self
                .active_definition()
                .is_some_and(|definition| definition.wants_settle_handler)
            {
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

    /// Rebuild the worker/reviewer state from the session transcript (the
    /// sidecar stores the mode; the transcript is the gate journal).
    fn reconstruct_gate(&self, context: &PluginContext) {
        self.reset_gate();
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
                    scan_subagent_calls(
                        message,
                        &mut generation,
                        &mut last_reviewer,
                        &mut last_worker,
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
            if let Some(path) = session.session_path() {
                if let Ok(journal) = std::fs::read_to_string(path.as_ref()) {
                    for line in journal.lines() {
                        let Ok(entry) = serde_json::from_str::<Value>(line) else {
                            continue;
                        };
                        if entry.get("type").and_then(Value::as_str) != Some("message") {
                            continue;
                        }
                        if let Some(message) = entry.get("message") {
                            scan_subagent_calls(
                                message,
                                &mut generation,
                                &mut last_reviewer,
                                &mut last_worker,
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
    fn restore_from_context(&self, context: &PluginContext) {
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
            .and_then(|session| session.session_path())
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
                Some(definition) if definition.wants_settle_handler => {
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
    }

    /// A resumed model must not infer its state from old history. Tell it
    /// explicitly which mode is active and whether the approved contract is
    /// still open. Plain Normal sessions have nothing to announce.
    fn resume_transition_message(&self) -> Option<String> {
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

    fn context(&self) -> Option<PluginContext> {
        self.context
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
    }

    fn set_context(&self, context: PluginContext) {
        *self
            .context
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(context);
    }

    fn session_identity(&self) -> (Option<String>, Option<PathBuf>) {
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

    fn set_session_identity(&self, context: &PluginContext) {
        let (id, path) = context
            .session()
            .map(|session| {
                (
                    session.session_id().map(|id| id.to_string()),
                    session
                        .session_path()
                        .map(|path| path.as_ref().to_path_buf()),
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
    fn foreman_snapshot(&self) -> panel::ForemanSnapshot {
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
    fn refresh_status(&self) {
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
    fn refresh_foreman_band(&self, context: &PluginContext) {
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

    fn notify(&self, message: &str) {
        self.notify_level(NotifyLevel::Info, message);
    }

    fn notify_level(&self, level: NotifyLevel, message: &str) {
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
    fn publish_verification_note(&self, note: &str) {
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
    fn report_checks(&self) -> Vec<String> {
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
    fn report_baseline(&self) -> Option<Vec<u64>> {
        self.active_contract()
            .and_then(|contract| contract.evidence_baseline)
    }

    /// Why a foreman run ended UNVERIFIED, as one short sentence.
    fn unverified_reason(&self, payload: &Value) -> String {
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
    fn emit_delivery_report(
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
        let collected = collect_report_evidence(payload, &commands, baseline.as_deref());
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

/// Build a [`panel::UsageLine`] from the worker rows and the main-agent ledger.
fn usage_line_from(
    workers: &[panel::WorkerLine],
    main: journal::MainUsage,
    context_tokens: Option<u64>,
    context_window: Option<u64>,
) -> panel::UsageLine {
    let mut line = panel::UsageLine {
        main_tokens: main.tokens(),
        context_tokens,
        context_window,
        ..panel::UsageLine::default()
    };
    line.input = main.input;
    line.output = main.output;
    line.cache_read = main.cache_read;
    line.cache_write = main.cache_write;
    line.cost = main.cost;
    line.turns = main.turns;
    for worker in workers {
        line.worker_tokens = line.worker_tokens.saturating_add(worker.tokens);
        line.input = line.input.saturating_add(worker.input);
        line.output = line.output.saturating_add(worker.output);
        line.cache_read = line.cache_read.saturating_add(worker.cache_read);
        line.cache_write = line.cache_write.saturating_add(worker.cache_write);
        line.cost += worker.cost;
        line.turns = line.turns.saturating_add(worker.turns);
    }
    line
}

/// The subagent activity board's progress rows (`{workers: [...]}`), parsed
/// into the pure [`panel::WorkerLine`] shape.
fn parse_worker_lines(data: &Value) -> Vec<panel::WorkerLine> {
    let Some(rows) = data.get("workers").and_then(Value::as_array) else {
        return Vec::new();
    };
    rows.iter()
        .map(|row| panel::WorkerLine {
            agent: row
                .get("agent")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_owned(),
            task: row
                .get("task")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_owned(),
            state: row
                .get("state")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_owned(),
            elapsed_ms: row.get("elapsed_ms").and_then(Value::as_u64).unwrap_or(0),
            turns: row.get("turns").and_then(Value::as_u64).unwrap_or(0),
            tokens: row.get("tokens").and_then(Value::as_u64).unwrap_or(0),
            input: row.get("input").and_then(Value::as_u64).unwrap_or(0),
            output: row
                .get("output_tokens")
                .and_then(Value::as_u64)
                .unwrap_or(0),
            cache_read: row.get("cache_read").and_then(Value::as_u64).unwrap_or(0),
            cache_write: row.get("cache_write").and_then(Value::as_u64).unwrap_or(0),
            cost: row.get("cost").and_then(Value::as_f64).unwrap_or(0.0),
            model: row.get("model").and_then(Value::as_str).map(str::to_owned),
            last: row
                .get("last")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_owned(),
            error: row.get("error").and_then(Value::as_str).map(str::to_owned),
        })
        .collect()
}

/// The usage block of an assistant `message_end` payload:
/// `(input, output, cache_read, cache_write, cost_total)`.
fn assistant_usage(payload: &Value) -> Option<(u64, u64, u64, u64, f64)> {
    let message = payload.get("message")?;
    if message.get("role").and_then(Value::as_str) != Some("assistant") {
        return None;
    }
    let usage = message.get("usage")?;
    let input = usage.get("input").and_then(Value::as_u64).unwrap_or(0);
    let output = usage.get("output").and_then(Value::as_u64).unwrap_or(0);
    let cache_read = usage.get("cacheRead").and_then(Value::as_u64).unwrap_or(0);
    let cache_write = usage.get("cacheWrite").and_then(Value::as_u64).unwrap_or(0);
    let cost = usage
        .pointer("/cost/total")
        .and_then(Value::as_f64)
        .unwrap_or(0.0);
    // Synthetic assistant messages (a stop injected at a budget/turn cap or a
    // degenerate-loop exit) carry `AssistantMessage::default()` usage: all
    // zeros. Booking them would add a phantom turn to `Main: N turns`.
    if input == 0 && output == 0 && cache_read == 0 && cache_write == 0 && cost == 0.0 {
        return None;
    }
    Some((input, output, cache_read, cache_write, cost))
}

/// The verdict of a rendered report's headline (`FOREMAN REPORT · VERIFIED`),
/// used to restore the report dedupe key from the journal.
fn report_verdict_from_text(text: &str) -> Option<delivery_report::Verdict> {
    let first = text.lines().next()?.trim();
    let label = first.rsplit('·').next()?.trim();
    delivery_report::Verdict::from_label(label)
}

/// Rebuild the panel's `Last delivery:` view from a journal-restored report
/// text.
#[doc(hidden)]
pub fn report_line_from_text_for_tests(text: &str) -> Option<panel::ReportLine> {
    report_line_from_text(text)
}

/// Rebuild the panel's one-line `Last delivery:` view from a report text (used
/// when a journal restore brings back `last_report`).
fn report_line_from_text(text: &str) -> Option<panel::ReportLine> {
    let first = text.lines().next()?.trim();
    let verdict = first.rsplit('·').next()?.trim().to_ascii_lowercase();
    if verdict != "verified" && verdict != "unverified" {
        return None;
    }
    let mut changed_files: Vec<String> = Vec::new();
    let mut reason: Option<String> = None;
    for line in text.lines().skip(1) {
        let line = line.trim();
        if let Some(rest) = line.strip_prefix("Changed: ") {
            if rest.starts_with("no worker") {
                continue;
            }
            changed_files = parse_changed_files(rest);
        } else if let Some(rest) = line.strip_prefix("Reason: ") {
            reason = Some(rest.to_owned());
        }
    }
    Some(panel::ReportLine {
        verdict,
        changed_files,
        reason,
    })
}

/// Parse the `Changed:` row back into file names from the rendered report:
/// `3 files — src/a.rs, src/b.rs, tests/x.rs` / `1 file — src/a.rs` /
/// `9 files — f0, f1, … +3 more` (the tail count stays a count, not a name).
fn parse_changed_files(rest: &str) -> Vec<String> {
    let count = rest
        .split_whitespace()
        .next()
        .and_then(|count| count.parse::<usize>().ok())
        .unwrap_or(0);
    let names: Vec<String> = rest
        .split_once('—')
        .map(|(_, names)| {
            names
                .split(',')
                .map(str::trim)
                .filter(|name| !name.is_empty())
                // The `… +N more` tail is a count, not a path.
                .filter(|name| !name.starts_with('…') && !name.starts_with("+"))
                .map(str::to_owned)
                .collect()
        })
        .unwrap_or_default();
    if names.len() >= count {
        names
    } else {
        // A row clipped by a narrow width: keep what was visible and pad the
        // unknown rest with empty placeholders so the count stays right.
        let mut files = names;
        files.resize(count, String::new());
        files
    }
}

/// The deliverable evidence gathered from a settle payload.
#[derive(Default)]
struct CollectedReport {
    changed_files: Vec<String>,
    reviewer: Option<delivery_report::ReviewerLine>,
    worktrees: Vec<delivery_report::WorktreeLine>,
    workers: Vec<panel::WorkerLine>,
    checks: Vec<delivery_report::CheckLine>,
}

/// Scan the settle payload for every `subagent` result row, grouped by call,
/// newest call first and rows within one call in their original order.
///
/// `contextEntries` is tried before `llmMessages` because only the former
/// keeps the structured `details.results` of a background call; the same call
/// seen in both lists is counted once.
fn all_subagent_result_calls<'a>(payload: &'a Value) -> Vec<Vec<&'a Value>> {
    let mut calls: Vec<Vec<&'a Value>> = Vec::new();
    let mut seen_calls: HashSet<String> = HashSet::new();
    for pointer in ["/context/contextEntries", "/context/llmMessages"] {
        let Some(entries) = payload.pointer(pointer).and_then(Value::as_array) else {
            continue;
        };
        for entry in entries.iter().rev() {
            let tool = entry
                .pointer("/details/toolName")
                .or_else(|| entry.get("toolName"))
                .or_else(|| entry.pointer("/sourceEntry/details/toolName"))
                .or_else(|| entry.pointer("/sourceEntry/message/toolName"))
                .and_then(Value::as_str);
            if tool != Some("subagent") {
                continue;
            }
            let call = entry
                .get("toolCallId")
                .and_then(Value::as_str)
                .or_else(|| entry.pointer("/details/callId").and_then(Value::as_str))
                .or_else(|| {
                    entry
                        .pointer("/sourceEntry/details/callId")
                        .and_then(Value::as_str)
                })
                .or_else(|| {
                    entry
                        .pointer("/sourceEntry/message/toolCallId")
                        .and_then(Value::as_str)
                })
                .unwrap_or_default()
                .to_owned();
            let found = [
                "/details/details/results",
                "/sourceEntry/details/details/results",
                "/details/results",
                "/sourceEntry/details/results",
                "/sourceEntry/message/details/details/results",
                "/sourceEntry/message/details/results",
            ]
            .iter()
            .find_map(|pointer| entry.pointer(pointer).and_then(Value::as_array));
            let Some(list) = found else {
                continue;
            };
            if list.is_empty() {
                continue;
            }
            if !call.is_empty() && !seen_calls.insert(call) {
                continue;
            }
            calls.push(list.iter().collect());
        }
    }
    calls
}

/// One result row's failure fact, matching `worker_failed`'s per-child rules.
fn result_row_failed(row: &Value) -> bool {
    row.get("exitCode")
        .and_then(Value::as_i64)
        .is_some_and(|code| code != 0)
        || matches!(
            row.get("stopReason").and_then(Value::as_str),
            Some("error" | "aborted" | "length")
        )
        || row.get("stderr").is_some_and(|value| !value.is_null())
        || row
            .get("errorMessage")
            .is_some_and(|value| !value.is_null())
}

fn push_unique(list: &mut Vec<String>, value: &str) {
    let value = value.trim();
    if value.is_empty() || list.iter().any(|existing| existing == value) {
        return;
    }
    if list.len() < 64 {
        list.push(value.to_owned());
    }
}

/// Tool-call arguments as a JSON object, accepting the map wire shape and a
/// stringified object.
fn tool_call_arguments(block: &Value) -> Option<Value> {
    match block.get("arguments") {
        Some(Value::String(text)) => serde_json::from_str::<Value>(text).ok(),
        Some(value @ Value::Object(_)) => Some(value.clone()),
        _ => None,
    }
}

/// Files one worker result row wrote or edited (`write` / `edit` /
/// `apply_patch` tool calls in its child transcript).
fn collect_changed_files(row: &Value, files: &mut Vec<String>) {
    let Some(messages) = row.get("messages").and_then(Value::as_array) else {
        return;
    };
    // A write/edit that errored (a refused path, a mismatched edit) did not
    // change the file; pair the call id with its result's error flag.
    let mut failed_calls: HashSet<&str> = HashSet::new();
    for message in messages {
        if message.get("role").and_then(Value::as_str) == Some("toolResult")
            && message.get("isError").and_then(Value::as_bool) == Some(true)
        {
            if let Some(id) = message.get("toolCallId").and_then(Value::as_str) {
                failed_calls.insert(id);
            }
        }
    }
    for message in messages {
        let Some(blocks) = message.get("content").and_then(Value::as_array) else {
            continue;
        };
        for block in blocks {
            if block.get("type").and_then(Value::as_str) != Some("toolCall") {
                continue;
            }
            if block
                .get("id")
                .and_then(Value::as_str)
                .is_some_and(|id| failed_calls.contains(id))
            {
                continue;
            }
            let name = block
                .get("name")
                .and_then(Value::as_str)
                .unwrap_or_default();
            let Some(arguments) = tool_call_arguments(block) else {
                continue;
            };
            match name {
                "write" | "edit" => {
                    if let Some(path) = arguments
                        .get("path")
                        .or_else(|| arguments.get("file_path"))
                        .and_then(Value::as_str)
                    {
                        push_unique(files, path);
                    }
                }
                "apply_patch" => {
                    let text = arguments
                        .get("patch")
                        .or_else(|| arguments.get("input"))
                        .or_else(|| arguments.get("content"))
                        .and_then(Value::as_str)
                        .unwrap_or_default();
                    for line in text.lines() {
                        let trimmed = line.trim();
                        for prefix in [
                            "*** Add File: ",
                            "*** Update File: ",
                            "*** Delete File: ",
                            "*** Move to: ",
                        ] {
                            if let Some(path) = trimmed.strip_prefix(prefix) {
                                push_unique(files, path);
                            }
                        }
                    }
                }
                _ => {}
            }
        }
    }
}

/// The usage block of one result row (`SingleResult.usage`).
fn result_row_usage(row: &Value) -> (u64, u64, u64, u64, f64, u64) {
    let Some(usage) = row.get("usage") else {
        return (0, 0, 0, 0, 0.0, 0);
    };
    let input = usage.get("input").and_then(Value::as_u64).unwrap_or(0);
    let output = usage.get("output").and_then(Value::as_u64).unwrap_or(0);
    let cache_read = usage.get("cacheRead").and_then(Value::as_u64).unwrap_or(0);
    let cache_write = usage.get("cacheWrite").and_then(Value::as_u64).unwrap_or(0);
    let cost = usage.get("cost").and_then(Value::as_f64).unwrap_or(0.0);
    let turns = usage.get("turns").and_then(Value::as_u64).unwrap_or(0);
    (input, output, cache_read, cache_write, cost, turns)
}

/// Build the worker rows, changed files and worktree outcomes from the
/// payload's subagent result rows.
fn collect_report_evidence(
    payload: &Value,
    commands: &[String],
    baseline: Option<&[u64]>,
) -> CollectedReport {
    let mut collected = CollectedReport::default();
    let calls = all_subagent_result_calls(payload);
    // Flatten to call order (oldest call first, rows inside a call in their
    // original order) so a parallel batch keeps the order the foreman asked
    // for. The reviewer verdict is read from the newest call that had one.
    let rows: Vec<&Value> = calls.iter().rev().flatten().copied().collect();
    for row in &rows {
        let agent = row.get("agent").and_then(Value::as_str).unwrap_or_default();
        if agent != "reviewer" {
            continue;
        }
        let text = final_assistant_text(row.get("messages")).unwrap_or_default();
        let verdict = reviewer_evidence(&text);
        // A failed reviewer call is a FAIL even if its text looked like a
        // pass; the gate never treats an errored reviewer as evidence.
        let pass = verdict.pass && !result_row_failed(row);
        // `rows` is call-order (oldest first), so the newest reviewer verdict
        // wins by overwriting on each reviewer row.
        collected.reviewer = Some(delivery_report::ReviewerLine {
            pass,
            evidence: verdict.evidence,
            visual: verdict.visual,
        });
    }
    for row in rows {
        let agent = row
            .get("agent")
            .and_then(Value::as_str)
            .unwrap_or("worker")
            .to_owned();
        let task = row
            .get("task")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_owned();
        let failed = result_row_failed(row);
        let pending = row.get("pending").and_then(Value::as_bool) == Some(true);
        let state = if pending {
            // A parallel placeholder is still running; its `exitCode: -1` is
            // the upstream sentinel, not a failure. Only an explicit error on
            // the row makes it failed.
            if row
                .get("errorMessage")
                .is_some_and(|value| !value.is_null())
                || row.get("stderr").is_some_and(|value| !value.is_null())
                || matches!(
                    row.get("stopReason").and_then(Value::as_str),
                    Some("error" | "aborted" | "length")
                )
            {
                "failed"
            } else {
                "running"
            }
        } else if failed {
            "failed"
        } else {
            "done"
        };
        let (input, output, cache_read, cache_write, cost, turns) = result_row_usage(row);
        let output_text = final_assistant_text(row.get("messages")).unwrap_or_default();
        let error = row
            .get("errorMessage")
            .or_else(|| row.get("stderr"))
            .and_then(Value::as_str)
            .map(str::to_owned);
        collect_changed_files(row, &mut collected.changed_files);
        if let Some(worktree) = row.get("worktree") {
            if !worktree.is_null() {
                collected.worktrees.push(delivery_report::WorktreeLine {
                    branch: worktree
                        .get("branch")
                        .and_then(Value::as_str)
                        .unwrap_or_default()
                        .to_owned(),
                    path: worktree
                        .get("path")
                        .and_then(Value::as_str)
                        .unwrap_or_default()
                        .to_owned(),
                    base: worktree
                        .get("base")
                        .and_then(Value::as_str)
                        .unwrap_or_default()
                        .to_owned(),
                    merged: worktree.get("merged").and_then(Value::as_bool) == Some(true),
                    cleaned: worktree.get("cleaned").and_then(Value::as_bool) == Some(true),
                    error: worktree
                        .get("error")
                        .and_then(Value::as_str)
                        .map(str::to_owned),
                });
            }
        }
        collected.workers.push(panel::WorkerLine {
            agent,
            task,
            state: state.to_owned(),
            elapsed_ms: 0,
            turns,
            tokens: input.saturating_add(output).saturating_add(cache_read),
            input,
            output,
            cache_read,
            cache_write,
            cost,
            model: row.get("model").and_then(Value::as_str).map(str::to_owned),
            last: panel::first_line(&output_text).to_owned(),
            error,
        });
    }
    collected.checks = collect_checks(payload, commands, baseline);
    collected
}

/// Match declared verification commands against successful/failed shell tool
/// results in the payload's model transcript.
///
/// Only evidence after the last workspace mutation (and after the contract's
/// approval baseline, when one exists) counts: a check that passed before a
/// later edit says nothing about the delivered code, the same rule the gate
/// applies in `verification_evidence_passed`.
fn collect_checks(
    payload: &Value,
    commands: &[String],
    baseline: Option<&[u64]>,
) -> Vec<delivery_report::CheckLine> {
    if commands.is_empty() {
        return Vec::new();
    }
    let Some(messages) = payload
        .pointer("/context/llmMessages")
        .or_else(|| payload.pointer("/context/contextMessages"))
        .and_then(Value::as_array)
    else {
        return commands
            .iter()
            .map(|command| delivery_report::CheckLine {
                command: command.clone(),
                result: "not_run".to_owned(),
            })
            .collect();
    };
    let mut call_commands: HashMap<String, String> = HashMap::new();
    let mut last_mutation: Option<usize> = None;
    for (index, message) in messages.iter().enumerate() {
        let Some(blocks) = message.get("content").and_then(Value::as_array) else {
            continue;
        };
        for block in blocks {
            if block.get("type").and_then(Value::as_str) != Some("toolCall") {
                continue;
            }
            let name = block
                .get("name")
                .and_then(Value::as_str)
                .unwrap_or_default();
            if matches!(name, "bash" | "shell" | "powershell" | "sh") {
                let Some(arguments) = tool_call_arguments(block) else {
                    continue;
                };
                let (Some(id), Some(command)) = (
                    block.get("id").and_then(Value::as_str),
                    arguments.get("command").and_then(Value::as_str),
                ) else {
                    continue;
                };
                let command = command.trim().to_owned();
                let is_declared = commands.iter().any(|declared| declared.trim() == command);
                if !is_declared {
                    last_mutation = Some(index);
                }
                call_commands.insert(id.to_owned(), command);
            } else if matches!(name, "write" | "edit" | "apply_patch") {
                last_mutation = Some(index);
            } else if name == "subagent" {
                let agents = block
                    .get("arguments")
                    .map(subagent_agents)
                    .unwrap_or_default();
                if pir_builtin_mode::has_worker(&agents) {
                    last_mutation = Some(index);
                }
            }
        }
    }
    let mut outcomes: HashMap<String, bool> = HashMap::new();
    for (position, message) in messages.iter().enumerate() {
        if last_mutation.is_some_and(|mutation| mutation > position) {
            continue;
        }
        if let Some(baseline) = baseline {
            if message
                .get("toolCallId")
                .and_then(Value::as_str)
                .is_some_and(|id| baseline.contains(&journal::call_id_hash(id)))
            {
                continue;
            }
        }
        let command = message
            .get("toolCallId")
            .and_then(Value::as_str)
            .and_then(|id| call_commands.get(id).cloned())
            .or_else(|| {
                message
                    .pointer("/details/command")
                    .and_then(Value::as_str)
                    .map(|command| command.trim().to_owned())
            });
        let Some(command) = command else {
            continue;
        };
        if !commands.iter().any(|declared| declared.trim() == command) {
            continue;
        }
        // Prefer the machine-readable exit status (bash `structuredContent`
        // and legacy `details.exitCode`); fall back to the text status line
        // only when neither is present.
        let structured_exit = message
            .pointer("/structuredContent/exit_code")
            .and_then(Value::as_i64)
            .or_else(|| message.pointer("/details/exitCode").and_then(Value::as_i64));
        let text = text_content(message.get("content")).to_ascii_lowercase();
        let failed = message.get("isError").and_then(Value::as_bool) == Some(true)
            || structured_exit.is_some_and(|code| code != 0)
            || ["command failed", "command aborted", "command timed out"]
                .iter()
                .any(|marker| text.contains(marker))
            || (structured_exit.is_none()
                && text.contains("command exited with code ")
                && !text.contains("command exited with code 0"));
        outcomes.insert(command, !failed);
    }
    commands
        .iter()
        .map(|command| delivery_report::CheckLine {
            command: command.clone(),
            result: match outcomes.get(command.trim()) {
                Some(true) => "passed",
                Some(false) => "failed",
                None => "not_run",
            }
            .to_owned(),
        })
        .collect()
}

/// First-line JSON verdict object (`{"verdict":...}`) when the reviewer used
/// the structured contract, matching `structured_verdict`'s fence handling.
fn first_verdict_json(text: &str) -> Option<Value> {
    let line = text
        .lines()
        .map(str::trim)
        .map(|line| {
            line.trim_start_matches(|character: char| {
                matches!(character, '*' | '#' | '`' | '_' | '>' | '-') || character.is_whitespace()
            })
        })
        .map(|line| line.trim_start_matches("json").trim())
        .find(|line| !line.is_empty())?;
    let start = line.find('{')?;
    let end = line.rfind('}')?;
    if end <= start {
        return None;
    }
    serde_json::from_str::<Value>(&line[start..=end]).ok()
}

/// The reviewer's verdict, evidence and visual tag from its final text.
fn reviewer_evidence(text: &str) -> delivery_report::ReviewerLine {
    if let Some(value) = first_verdict_json(text) {
        let verdict = value
            .get("verdict")
            .and_then(Value::as_str)
            .map(|verdict| verdict.trim().to_ascii_uppercase());
        if matches!(verdict.as_deref(), Some("PASS") | Some("FAIL")) {
            let evidence = value
                .get("evidence")
                .and_then(Value::as_str)
                .or_else(|| value.get("summary").and_then(Value::as_str))
                .unwrap_or_default()
                .to_owned();
            let visual = match value.get("visual") {
                Some(Value::Bool(true)) => "verified".to_owned(),
                Some(Value::Bool(false)) => "failed".to_owned(),
                Some(Value::String(text)) => text.clone(),
                _ => String::new(),
            };
            return delivery_report::ReviewerLine {
                pass: verdict.as_deref() == Some("PASS"),
                evidence,
                visual,
            };
        }
    }
    let pass = verdict_is_pass(text);
    // A plain-text reviewer names its verdict on the first line and puts the
    // supporting fact on an `Evidence:` line. Reporting only the verdict
    // (`"PASS"`) makes the delivery report's evidence clause redundant; use
    // the explicit evidence line when one is present.
    let mut lines = text.lines().map(str::trim).filter(|line| !line.is_empty());
    let first = lines.next().unwrap_or("");
    let evidence = lines
        .find_map(|line| {
            let lower = line.to_ascii_lowercase();
            lower
                .strip_prefix("evidence:")
                .map(|_| line[9..].trim().to_owned())
        })
        .filter(|evidence| !evidence.is_empty())
        .unwrap_or_else(|| first.to_owned());
    delivery_report::ReviewerLine {
        pass,
        evidence,
        visual: String::new(),
    }
}

/// The reviewer's final assistant text for `call_id`, when the payload has it.
fn reviewer_text(payload: &Value, call_id: &str) -> Option<String> {
    let result = subagent_result(payload, call_id)?;
    if result.is_error
        || result
            .status
            .is_some_and(|status| !status.eq_ignore_ascii_case("ok"))
    {
        return None;
    }
    match result.results {
        Some(results) => {
            let reviewer = results
                .iter()
                .rev()
                .find(|entry| entry.get("agent").and_then(Value::as_str) == Some("reviewer"))?;
            if result_row_failed(reviewer) {
                return None;
            }
            final_assistant_text(reviewer.get("messages"))
        }
        None => Some(text_content(result.content)),
    }
}

/// A short failure reason from a failed worker call's result row.
fn worker_failure_detail(payload: &Value, call_id: &str) -> Option<String> {
    let result = subagent_result(payload, call_id)?;
    if let Some(results) = result.results {
        for entry in results
            .iter()
            .filter(|entry| entry.get("agent").and_then(Value::as_str) != Some("reviewer"))
        {
            if let Some(error) = entry
                .get("errorMessage")
                .or_else(|| entry.get("stderr"))
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|error| !error.is_empty())
            {
                return Some(panel::clip(error, 200));
            }
            if let Some(reason) = entry.get("stopReason").and_then(Value::as_str) {
                if matches!(reason, "error" | "aborted" | "length") {
                    return Some(format!("worker stopped: {reason}"));
                }
            }
            if let Some(code) = entry
                .get("exitCode")
                .and_then(Value::as_i64)
                .filter(|code| *code != 0)
            {
                return Some(format!("worker exited with code {code}"));
            }
        }
    }
    let content = text_content(result.content);
    let text = panel::first_line(&content);
    (!text.is_empty()).then(|| panel::clip(text, 200).to_owned())
}

/// The text body of a custom message (string or `{type:"text"}` blocks).
fn custom_message_body(message: &Value) -> String {
    match message.get("content") {
        Some(Value::String(text)) => text.clone(),
        Some(Value::Array(blocks)) => blocks
            .iter()
            .filter_map(|block| block.get("text").and_then(Value::as_str))
            .collect::<Vec<_>>()
            .join("\n"),
        _ => String::new(),
    }
}

/// Renders a foreman gate / verification gate / report custom message as a
/// readable card: a titled rule followed by wrapped body text, instead of the
/// default `[customType]` label plus a JSON dump.
struct GateMessageRenderer {
    fallback_title: &'static str,
}

impl MessageRenderer for GateMessageRenderer {
    fn render(&self, message: &Value, width: usize) -> RendererOutcome {
        let width = width.max(24);
        let title = match message.get("customType").and_then(Value::as_str) {
            Some(GATE_CUSTOM_TYPE) => "Foreman gate · reviewer required".to_owned(),
            Some(VERIFICATION_GATE_CUSTOM_TYPE) => {
                "Execution contract · verification required".to_owned()
            }
            Some(REPORT_CUSTOM_TYPE) => "Foreman delivery report".to_owned(),
            _ => self.fallback_title.to_owned(),
        };
        let mut lines: Vec<String> = Vec::new();
        lines.push(panel::clip(&format!("── {title} ──"), width));
        let body = custom_message_body(message);
        let body = body.trim();
        if !body.is_empty() {
            // Drop the leading shout prefix when the title already says it:
            // `FOREMAN GATE: the latest worker…` reads as the message itself.
            let body = body
                .strip_prefix("FOREMAN GATE: ")
                .or_else(|| body.strip_prefix("EXECUTION CONTRACT: "))
                .or_else(|| body.strip_prefix("DECLARED CHECK: "))
                .unwrap_or(body);
            lines.push(String::new());
            lines.extend(panel::wrap_display(body, width, 200));
        }
        RendererOutcome {
            lines: Some(lines),
            text: None,
        }
    }
}

/// The dedicated foreman status band: one line under the editor.
///
/// A `WidgetFactory` rather than static text because static lines are padded
/// to the terminal width but never clipped — a long settings row would shove
/// the dock layout on a narrow terminal. A factory receives the real width on
/// every render, so [`panel::status_band`] can clip exactly once.
struct ForemanBandWidget {
    /// The latest state, refreshed by the plugin on every status change.
    snapshot: Arc<RwLock<panel::ForemanSnapshot>>,
}

impl crate::plugins::services::WidgetFactory for ForemanBandWidget {
    fn render(&self, context: &crate::plugins::services::FactoryRenderContext<'_>) -> Vec<String> {
        let snapshot = self
            .snapshot
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone();
        // A normal session renders the lightweight session band; a mode
        // renders the mode band. `normal_band` returns `None` for a normal
        // snapshot with nothing to report, so a stale activation can never
        // paint an empty row.
        let line = if snapshot.mode().is_none() {
            panel::normal_band(&snapshot, context.width)
        } else {
            panel::status_band(&snapshot, context.width)
        };
        line.into_iter().collect()
    }
}

/// The native `mode` builtin.
pub struct ModePlugin {
    info: PluginInfo,
    state: Arc<ModeState>,
    /// The plan bus subscriptions (`plan_decision`, `plan_progress`,
    /// `plan_toggle`). Kept so a rebind replaces the old callbacks instead of
    /// accumulating one set per bind; dropped with the plugin.
    ///
    /// Gated on `plan`: the constants live in `builtin::plan`, which does not
    /// exist in a `subagent`-only build (`mode` is compiled there, `plan` is
    /// not), and the subscribers have nothing to listen to without that
    /// plugin anyway.
    #[cfg(feature = "plan")]
    plan_bus: std::sync::Mutex<Option<crate::plugins::services::Subscription>>,
    #[cfg(feature = "plan")]
    plan_progress_bus: std::sync::Mutex<Option<crate::plugins::services::Subscription>>,
    #[cfg(feature = "plan")]
    plan_toggle_bus: std::sync::Mutex<Option<crate::plugins::services::Subscription>>,
    /// The todo builtin's `todos_progress` subscription. The band's `todos x/y`
    /// segment reads this instead of reaching into the todo plugin.
    ///
    /// Gated on `todo` for the same reason as the plan buses: `builtin::todo`
    /// only exists when that builtin is compiled in, and `mode` is built with
    /// just `subagent`.
    #[cfg(feature = "todo")]
    todo_bus: std::sync::Mutex<Option<crate::plugins::services::Subscription>>,
    /// The plan plugin's `plan_cancel` subscription (`/plan clear --force`).
    #[cfg(feature = "plan")]
    plan_cancel_bus: std::sync::Mutex<Option<crate::plugins::services::Subscription>>,
    /// The subagent activity board's `subagents_progress` subscription.
    /// `mode` is compiled only with the `subagent` feature, so no cfg gate.
    subagent_bus: std::sync::Mutex<Option<crate::plugins::services::Subscription>>,
}

impl ModePlugin {
    fn new() -> Self {
        Self {
            info: super::builtin_plugin_info(PLUGIN_NAME),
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

    /// Subscribe to the subagent activity board's progress channel.
    ///
    /// The board owns the live runs; the foreman band and panel are a second
    /// view of the same rows. Re-subscribing on every bind replaces the old
    /// session's callback (same rule as the plan/todo buses).
    fn subscribe_subagent_bus(&self, ctx: &PluginContext) {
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
    fn register_message_renderers(&self, ctx: &PluginContext) {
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
    fn subscribe_plan_bus(&self, ctx: &PluginContext) {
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
            crate::plugins::builtin::plan::PLAN_DECISION_CHANNEL,
            Arc::new(move |data| {
                let Some(id) = data.get("id").and_then(Value::as_str) else {
                    return;
                };
                let approved = data
                    .get("approved")
                    .and_then(Value::as_bool)
                    .unwrap_or(false);
                let feedback = data.get("feedback").and_then(Value::as_str);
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
                    apply_decision(&state, messages.as_deref(), &record, approved, feedback);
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
            crate::plugins::builtin::plan::PLAN_PROGRESS_CHANNEL,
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
            crate::plugins::builtin::plan::PLAN_TOGGLE_CHANNEL,
            Arc::new(move |_| {
                let target = if toggle_state.mode().label() == "plan" {
                    ModeId::normal()
                } else {
                    ModeId::new("plan")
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
            crate::plugins::builtin::plan::PLAN_CANCEL_CHANNEL,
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
    fn subscribe_todo_bus(&self, ctx: &PluginContext) {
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

impl AgentPlugin for ModePlugin {
    fn info(&self) -> &PluginInfo {
        &self.info
    }

    fn register(&self, ctx: &mut RegistrationContext<'_>) -> anyhow::Result<()> {
        // `submit_plan` is NOT registered here. It belongs to the mode that
        // accepts plans (`builtin:plan` registers it), so a build or a plan
        // without that plugin has no phantom plan tool in its available set.
        let state = Arc::clone(&self.state);
        let handler: CommandHandler = Arc::new(move |args: &str| {
            let state = Arc::clone(&state);
            let args = args.to_owned();
            Box::pin(async move { handle_mode_command(&state, &args) })
        });
        ctx.register_command(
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
            Some(CommandBackend::Rust(handler)),
        );
        let settings_state = Arc::clone(&self.state);
        let settings_handler: CommandHandler = Arc::new(move |args: &str| {
            let state = Arc::clone(&settings_state);
            let args = args.to_owned();
            Box::pin(async move { handle_foreman_command(&state, &args).await })
        });
        ctx.register_command(
            FOREMAN_COMMAND_NAME,
            Some(
                "Foreman panel and settings: /foreman [panel|status|report|clean] or \
                 /foreman worktree on|off, /foreman router inline|process, \
                 /foreman approvals auto|manual",
            ),
            Some(CommandBackend::Rust(settings_handler)),
        );
        let approvals_state = Arc::clone(&self.state);
        let approvals_handler: CommandHandler = Arc::new(move |args: &str| {
            let state = Arc::clone(&approvals_state);
            let args = args.to_owned();
            Box::pin(async move { handle_approvals_command(&state, &args).await })
        });
        ctx.register_command(
            APPROVALS_COMMAND_NAME,
            Some("Review pending foreman worker and plan approvals"),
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
        ctx.register_command(
            CHECK_COMMAND_NAME,
            Some(
                "Inspect or change the session's declared verification command: \
                 /check | /check set <command> | /check clear",
            ),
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
            || self
                .state
                .active_definition()
                .is_some_and(|definition| definition.wants_settle_handler)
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
                    let context = self.state.context();
                    if let Some(context) = context.as_ref().filter(|context| context.is_active()) {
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
                            if pir_builtin_mode::has_worker(&agents) {
                                self.state.record_subagent_agents(Some(&call_id), &agents);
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
                        let (id, created) =
                            self.state.submit_plan(&call_id, &plan, verification, tasks);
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
                                    crate::plugins::builtin::plan::PLAN_PANEL_OPEN_CHANNEL,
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
                        let has_worker = pir_builtin_mode::has_worker(&agents);
                        let settings = self.state.settings();
                        let call_id = event.str_field("toolCallId").unwrap_or_default().to_owned();
                        let worker_input = event.payload.get("input").unwrap_or(&Value::Null);
                        let worker_approval_id = approval_id(worker_input);
                        if has_worker
                            && settings.approvals == ApprovalMode::Manual
                            && !self.state.take_allow_for(&worker_approval_id)
                        {
                            let (id, created) = self.state.request_approval(&call_id, worker_input);
                            if created {
                                self.state.notify_level(
                                    NotifyLevel::Warning,
                                    &format!(
                                        "FOREMAN APPROVAL: worker delegation `{id}` is waiting. \
                                         Press ctrl+shift+m to decide (a/d/r), or run /approvals. \
                                         End your turn now; the decision arrives as a follow-up (no \
                                         sleeping/polling)."
                                    ),
                                );
                            }
                            return PluginEventOutcome::ToolCall {
                                block: true,
                                reason: Some(approval_block_reason(&id, settings)),
                                terminate: false,
                            };
                        }
                        if let Some(input) = event.tool_call_input_mut() {
                            apply_foreman_routing(input, settings, has_worker);
                            if !has_worker {
                                // Reviewer-only calls skip approval entirely,
                                // so they may never carry write-capable tools.
                                force_reviewer_subagent_tools(input);
                            }
                        }
                        self.state.record_subagent_agents(Some(&call_id), &agents);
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
                    session
                        .session_path()
                        .map(|path| path.as_ref().to_path_buf()),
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
        self.state.refresh_status();
        self.state.refresh_approval_status();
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

/// Factory for [`super::BUILTIN_EXTENSION_FACTORIES`].
pub fn new_mode_plugin() -> Arc<dyn AgentPlugin> {
    Arc::new(ModePlugin::new())
}

fn handle_mode_command(state: &ModeState, args: &str) -> CommandOutcome {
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
            let gated = state
                .definition(label)
                .is_some_and(|definition| definition.wants_settle_handler);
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
fn cancel_active_contract(state: &Arc<ModeState>, approval_id: &str, reason: Option<&str>) {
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
fn mode_json(state: &ModeState) -> String {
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
fn user_mode_switch(state: &ModeState, target: ModeId, force: bool) -> CommandOutcome {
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
fn resume_auto_lane_selection(state: &ModeState) -> CommandOutcome {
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

fn switch_mode(state: &ModeState, target: ModeId, force: bool) -> CommandOutcome {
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
    CommandOutcome {
        ok: true,
        error: Some(notice),
    }
}

/// Perform the mode transition's state mutation and persistence without the
/// user-facing guardrails. Used by the plan-approval flow, which switches to
/// Normal while the submit-plan run is still active (the busy check would
/// otherwise reject the transition and the execution follow-up would run in
/// plan mode).
fn apply_mode_with_notice(state: &ModeState, target: ModeId, notice: Option<&str>) {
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
fn mode_switch_message(state: &ModeState, target: &ModeId) -> String {
    state
        .definition(target.label())
        .map(|definition| definition.switch_message.to_string())
        .unwrap_or_else(|| "Normal mode restored.".to_owned())
}

/// Add the active mode contract to this run's prompt. Prefer the shared
/// `systemPromptOptions.sections` object (the same seam the memory builtin
/// uses) so other handlers' prompt changes survive; fall back to appending to
/// the already-rendered prompt only for hosts without options.
fn mode_prompt(event: PluginEvent<'_>, section: &str, prompt: &str) -> PluginEventOutcome {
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
fn with_transition(outcome: PluginEventOutcome, transition: Option<String>) -> PluginEventOutcome {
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

/// Read the persisted mode/settings from `<session>.mode.json`. Missing or
/// invalid state loads as normal/default.
fn persisted_mode_settings(context: &PluginContext) -> (ModeId, ModeSettings) {
    let Some(path) = sidecar_path(context) else {
        return (ModeId::normal(), ModeSettings::default());
    };
    let Ok(text) = std::fs::read_to_string(&path) else {
        return (ModeId::normal(), ModeSettings::default());
    };
    let Ok(value) = serde_json::from_str::<Value>(&text) else {
        return (ModeId::normal(), ModeSettings::default());
    };
    // Any label parses; whether this host can *enter* it is the registry's
    // question, answered in `restore_from_context`.
    let mode = value
        .get("mode")
        .and_then(Value::as_str)
        .map(ModeId::from_label)
        .unwrap_or_else(ModeId::normal);
    let settings = value
        .get("settings")
        .cloned()
        .and_then(|settings| serde_json::from_value(settings).ok())
        .unwrap_or_default();
    (mode, settings)
}

pub fn persist_mode(context: &PluginContext, mode: ModeId, settings: ModeSettings) {
    let Some(path) = sidecar_path(context) else {
        return;
    };
    persist_mode_path(&path, mode, settings);
}

/// Sidecar for the declared verification checks (`--check`).
///
/// Deliberately a separate file from `<session>.mode.json`: the mode sidecar
/// is rewritten wholesale by every mode transition, so a field stored there
/// would be lost the first time the user switches mode. Two files, two
/// owners, no read-modify-write dance.
const DECLARED_CHECKS_SUFFIX: &str = ".checks.json";

/// Sidecar for the lane D3 chose (`<session>.lane.json`), used until B1's task
/// record owns the lane. Same reason as the checks sidecar: the mode sidecar is
/// rewritten wholesale by every transition, and lane selection *causes* such a
/// transition.
const LANE_SIDECAR_SUFFIX: &str = ".lane.json";

/// Sidecar counting tasks in this session that ended UNVERIFIED
/// (`<session>.attempts.json`), the D2b sizing input.
///
/// **Why a sidecar rather than B1's task record.** The plan said D2b reads the
/// ledger in `pir-durable`, but nothing connects a session to a task record
/// today: `pir-core` never constructs one, and the record is created by a host
/// that does not exist yet. Reaching for it here would make lane selection
/// depend on that unbuilt wiring for a single `u32`. This sidecar has the same
/// shape as the checks one — per session, atomically written — and its writer
/// is the gate itself, which already knows when a task ended unverified.
///
/// **What counts as one failure.** A task that exhausted the gate's nudge
/// budget and was marked `Phase::Unverified`. Not a nudge, not a tool error: an
/// intervening fix must leave the count alone, or every retry would escalate.
const ATTEMPTS_SIDECAR_SUFFIX: &str = ".attempts.json";

/// How many tasks in this session ended UNVERIFIED.
///
/// Read at lane-selection time. `0` when the sidecar is absent, unreadable or
/// malformed — a missing count must never inflate a task into a bigger lane.
fn persisted_failed_attempts(context: &PluginContext) -> u32 {
    let Some(path) = context
        .session()
        .and_then(|session| session.session_path())
        .map(|path| path_for_suffix(path.as_ref(), ATTEMPTS_SIDECAR_SUFFIX))
    else {
        return 0;
    };
    let Ok(text) = std::fs::read_to_string(&path) else {
        return 0;
    };
    let Ok(value) = serde_json::from_str::<Value>(&text) else {
        return 0;
    };
    value
        .get("failed")
        .and_then(Value::as_u64)
        .and_then(|failed| u32::try_from(failed).ok())
        .unwrap_or(0)
}

/// Record one task in this session ending UNVERIFIED.
///
/// Returns the new count so the caller can log it. A write failure is
/// non-fatal: the count only affects *how a later task is sized*, and losing it
/// degrades to "size by the prompt alone", which is exactly the pre-D2b
/// behaviour.
fn record_failed_attempt(context: &PluginContext) -> u32 {
    let failed = persisted_failed_attempts(context).saturating_add(1);
    let Some(path) = context
        .session()
        .and_then(|session| session.session_path())
        .map(|path| path_for_suffix(path.as_ref(), ATTEMPTS_SIDECAR_SUFFIX))
    else {
        return failed;
    };
    let value = serde_json::json!({ "version": 1, "failed": failed });
    if let Err(error) = journal::write_atomic_json(&path, &value) {
        crate::ext_diag!(
            "[mode] failed to persist the unverified-task count to {}: {error}",
            path.display()
        );
    }
    failed
}

fn path_for_suffix(session_path: &Path, suffix: &str) -> PathBuf {
    let mut os = session_path.as_os_str().to_owned();
    os.push(suffix);
    PathBuf::from(os)
}

fn declared_checks_path_for(session_path: &Path) -> PathBuf {
    path_for_suffix(session_path, DECLARED_CHECKS_SUFFIX)
}

/// The session's declared checks and where they came from.
///
/// The source is what lets Medium mean something: a lane whose checks came
/// from a *planned task* carries a per-task guarantee, while a lane armed from
/// the `--check` line carries a per-project one. Both are `normal` with D1's
/// floor, so without this the two lanes would be indistinguishable in the
/// ledger — the exact claim §3.3 refuses to make.
///
/// A sidecar without `source` (written before this existed, or by `--check`)
/// reads as [`CheckSource::Flag`]: it can only have come from the flag, since
/// that was the only writer.
fn persisted_declared_checks_with_source(context: &PluginContext) -> (Vec<String>, CheckSource) {
    let Some(path) = context
        .session()
        .and_then(|session| session.session_path())
        .map(|path| declared_checks_path_for(path.as_ref()))
    else {
        return (Vec::new(), CheckSource::None);
    };
    let Ok(text) = std::fs::read_to_string(&path) else {
        return (Vec::new(), CheckSource::None);
    };
    let Ok(value) = serde_json::from_str::<Value>(&text) else {
        return (Vec::new(), CheckSource::None);
    };
    let checks: Vec<String> = value
        .get("checks")
        .and_then(Value::as_array)
        .map(|checks| {
            checks
                .iter()
                .filter_map(Value::as_str)
                .map(str::to_owned)
                .collect()
        })
        .unwrap_or_default();
    if checks.is_empty() {
        return (checks, CheckSource::None);
    }
    let source = value
        .get("source")
        .and_then(Value::as_str)
        .map(CheckSource::from_str)
        .unwrap_or(CheckSource::Flag);
    (checks, source)
}

/// Remove the persisted declared-checks sidecar.
///
/// `/check clear` must survive a restart: leaving the file would make the
/// clear session-only, and the next launch would silently re-arm the check the
/// user just removed. A missing file is success (nothing to delete).
fn delete_declared_checks(context: &PluginContext) {
    let Some(path) = context
        .session()
        .and_then(|session| session.session_path())
        .map(|path| declared_checks_path_for(path.as_ref()))
    else {
        return;
    };
    match std::fs::remove_file(&path) {
        Ok(()) => {}
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => crate::ext_diag!(
            "[mode] failed to remove declared checks at {}: {error}",
            path.display()
        ),
    }
}

fn persist_declared_checks(context: &PluginContext, checks: &[String], source: CheckSource) {
    let Some(path) = context
        .session()
        .and_then(|session| session.session_path())
        .map(|path| declared_checks_path_for(path.as_ref()))
    else {
        return;
    };
    let value = serde_json::json!({
        "version": 1,
        "checks": checks,
        "source": source.as_str(),
    });
    if let Err(error) = journal::write_atomic_json(&path, &value) {
        crate::ext_diag!(
            "[mode] failed to persist declared checks to {}: {error}",
            path.display()
        );
    }
}

/// The lane a resumed session was routed to, if a lane was recorded.
///
/// Read back so a `--resume` keeps the lane it was started with: a task that
/// was routed to `foreman` and interrupted is still that task, and re-sizing it
/// from a fresh prompt would silently re-route it. An unrecognised value reads
/// as "no recorded lane" rather than inventing one.
fn persisted_lane(context: &PluginContext) -> Option<LaneChoice> {
    let value = read_lane_record(context)?;
    let size = match value.get("lane").and_then(Value::as_str) {
        Some("small") => size::TaskSize::Small,
        Some("medium") => size::TaskSize::Medium,
        Some("large") => size::TaskSize::Large,
        _ => return None,
    };
    // Any label parses here. Whether this host can honour the lane is a
    // registry question the caller asks when it restores, so this stays a pure
    // parse (and a lane recorded by a plugin that is no longer loaded reads as
    // the baseline there rather than pretending a guarantee is armed).
    let mode = value
        .get("mode")
        .and_then(Value::as_str)
        .map(ModeId::from_label)
        .unwrap_or_else(ModeId::normal);
    Some(LaneChoice {
        size,
        mode,
        reason: size.reason(),
        check_source: value
            .get("checkSource")
            .and_then(Value::as_str)
            .map(CheckSource::from_str)
            .unwrap_or(CheckSource::None),
    })
}

/// Whether the human picked this session's mode, recorded the same way.
fn persisted_user_chose_mode(context: &PluginContext) -> bool {
    read_lane_record(context)
        .and_then(|value| value.get("userChose").and_then(Value::as_bool))
        .unwrap_or(false)
}

fn read_lane_record(context: &PluginContext) -> Option<Value> {
    let path = context
        .session()
        .and_then(|session| session.session_path())
        .map(|path| path_for_suffix(path.as_ref(), LANE_SIDECAR_SUFFIX))?;
    let text = std::fs::read_to_string(&path).ok()?;
    serde_json::from_str::<Value>(&text).ok()
}

fn persist_lane_record(context: &PluginContext, value: &Value) {
    let Some(path) = context
        .session()
        .and_then(|session| session.session_path())
        .map(|path| path_for_suffix(path.as_ref(), LANE_SIDECAR_SUFFIX))
    else {
        return;
    };
    if let Err(error) = journal::write_atomic_json(&path, value) {
        crate::ext_diag!(
            "[mode] failed to persist lane to {}: {error}",
            path.display()
        );
    }
}

pub fn persist_mode_path(path: &Path, mode: ModeId, settings: ModeSettings) {
    let value = serde_json::json!({
        "version": 2,
        "mode": mode.label(),
        "settings": settings,
    });
    if let Err(error) = journal::write_atomic_json(path, &value) {
        crate::ext_diag!(
            "[mode] failed to persist mode to {}: {error}",
            path.display()
        );
    }
}

pub fn sidecar_path(context: &PluginContext) -> Option<PathBuf> {
    let path = context.session()?.session_path()?;
    Some(sidecar_path_for(path.as_ref()))
}

pub fn sidecar_path_for(session_path: &Path) -> PathBuf {
    let mut os = session_path.as_os_str().to_owned();
    os.push(MODE_SIDECAR_SUFFIX);
    PathBuf::from(os)
}

/// The model-facing (nudge, cap-warning) pair for a contract's verification
/// gate.
///
/// A contract from an approved plan carries that plan, and the plan wording is
/// correct there. A declared-check floor (`--check`, `PIR_CHECK`) has NO plan —
/// telling the model that "the approved plan is not verified" sends it looking
/// for an approval that never happened (observed on a live `pir print --check`
/// run). Keying the wording off the plan's presence keeps each gate honest
/// without adding a second state flag.
pub fn contract_gate_messages(contract: &ExecutionContract) -> (&'static str, &'static str) {
    if contract.plan.trim().is_empty() {
        (
            DECLARED_CHECK_GATE_MESSAGE,
            DECLARED_CHECK_UNVERIFIED_MESSAGE,
        )
    } else {
        (VERIFICATION_GATE_MESSAGE, VERIFICATION_UNVERIFIED_MESSAGE)
    }
}

/// Find the first successful shell-command result that can satisfy the active
/// contract, returning its tool-call id. This is deliberately domain-neutral:
/// it checks tool facts only (call/result pairing, tool name, error flag, exit
/// code), never the command's meaning or an artifact format. It mirrors
/// `compaction::evidence`'s rules.
///
/// `baseline` holds call-id hashes that already existed when the plan was
/// approved. Those results can never satisfy the contract, so the gate does
/// not depend on a `PLAN APPROVED` text marker that compaction may erase.
fn verification_evidence_passed(
    payload: &Value,
    declared: &[String],
    baseline: &[u64],
) -> Option<String> {
    let messages = payload
        .pointer("/context/llmMessages")
        .and_then(Value::as_array)?;
    // Map tool call id -> (shell tool name, declared command argument). Mirrors
    // compaction::evidence so the strict path can compare exact commands.
    // While scanning, remember the last call that could change the workspace:
    // evidence only counts if it runs after every mutation, or a model could
    // verify and then edit the delivered code.
    let mut shell_calls: HashMap<String, Option<String>> = HashMap::new();
    let mut last_mutation: Option<usize> = None;
    for (index, message) in messages.iter().enumerate() {
        let Some(assistant) = message.get("content").and_then(Value::as_array) else {
            continue;
        };
        for block in assistant {
            if block.get("type").and_then(Value::as_str) != Some("toolCall") {
                continue;
            }
            let name = block
                .get("name")
                .and_then(Value::as_str)
                .unwrap_or_default();
            if matches!(name, "bash" | "shell" | "powershell" | "sh") {
                let command = block
                    .get("arguments")
                    .and_then(|args| args.get("command"))
                    .and_then(Value::as_str);
                let is_declared = command
                    .is_some_and(|command| declared.iter().any(|d| d.trim() == command.trim()));
                if !is_declared {
                    last_mutation = Some(index);
                }
                if let Some(id) = block.get("id").and_then(Value::as_str) {
                    shell_calls.insert(id.to_owned(), command.map(str::to_owned));
                }
                continue;
            }
            if matches!(name, "write" | "edit" | "apply_patch") {
                last_mutation = Some(index);
                continue;
            }
            if name == "subagent" {
                let agents = block
                    .get("arguments")
                    .map(subagent_agents)
                    .unwrap_or_default();
                if pir_builtin_mode::has_worker(&agents) {
                    last_mutation = Some(index);
                }
            }
        }
    }
    messages.iter().enumerate().find_map(|(position, result)| {
        if last_mutation.is_some_and(|mutation| mutation > position) {
            return None;
        }
        let call_id = result
            .get("toolCallId")
            .and_then(Value::as_str)
            .unwrap_or_default();
        if call_id.is_empty() {
            return None;
        }
        // A call that predates approval is investigation evidence, not
        // execution evidence.
        if baseline.contains(&journal::call_id_hash(call_id)) {
            return None;
        }
        let tool_name = result
            .get("toolName")
            .and_then(Value::as_str)
            .unwrap_or_default();
        let paired = shell_calls.get(call_id);
        let is_shell =
            paired.is_some() || matches!(tool_name, "bash" | "shell" | "powershell" | "sh");
        if !is_shell || result.get("isError").and_then(Value::as_bool) == Some(true) {
            return None;
        }
        // Strict contract: the executed command must equal one of the declared
        // commands verbatim (trim only). No substring or shell-semantic parsing.
        let actual = paired
            .and_then(|entry| entry.as_deref())
            .or_else(|| result.pointer("/details/command").and_then(Value::as_str))
            .map(str::trim)?;
        if !declared.iter().any(|expected| expected.trim() == actual) {
            return None;
        }
        // Explicit non-zero exit code anywhere in details -> fail.
        if result
            .pointer("/details/exitCode")
            .and_then(Value::as_i64)
            .is_some_and(|code| code != 0)
        {
            return None;
        }
        let text = text_content(result.get("content"));
        let lower = text.to_ascii_lowercase();
        for marker in ["command failed", "command aborted", "command timed out"] {
            if lower.contains(marker) {
                return None;
            }
        }
        let has_status = lower.contains("command exited with code ");
        let ok = if has_status {
            lower.contains("command exited with code 0")
        } else {
            !text.trim().is_empty()
        };
        ok.then(|| call_id.to_owned())
    })
}

/// Whether the transcript shows a declared check FAILING before a write, and
/// the contract then passing.
///
/// Measured on a live `pir print --check "cat absent.txt"`: the model created
/// the missing file and re-ran the check, so the gate legitimately saw exit 0.
/// The gate is domain-neutral and cannot know whether `absent.txt` was the
/// work product or a fabricated input, so it keeps the pass and reports the
/// shape instead.
///
/// Two independent triggers, because the failure can be in either place:
///
/// - `failed_earlier`: a previous settle already gated this contract, so the
///   check did not pass the first time. The earlier failed RESULT is gone by
///   now (each settle gets its own projection), so this flag is the only
///   trace of it.
/// - A failed declared-command result still IN this projection.
///
/// Either one, plus a workspace write before the passing result, is the shape.
fn workspace_writes_after_failure(
    payload: &Value,
    declared: &[String],
    passed_call: &str,
    failed_earlier: bool,
) -> bool {
    let Some(messages) = payload
        .pointer("/context/llmMessages")
        .and_then(Value::as_array)
    else {
        return false;
    };
    // Position of the successful call that settled the contract; a write and a
    // failure only count if they landed BEFORE that result.
    let Some(passed_at) = messages
        .iter()
        .position(|message| message.get("toolCallId").and_then(Value::as_str) == Some(passed_call))
    else {
        return false;
    };
    let before = &messages[..passed_at];
    // The command each call id asked for, from the assistant's `toolCall`
    // block: a real bash RESULT carries no `details.command` (only the
    // truncation branch sets `details`), so the command cannot be read there.
    let mut shell_calls: HashMap<&str, &str> = HashMap::new();
    for message in before {
        let Some(blocks) = message.get("content").and_then(Value::as_array) else {
            continue;
        };
        for block in blocks {
            if block.get("type").and_then(Value::as_str) != Some("toolCall")
                || !matches!(
                    block.get("name").and_then(Value::as_str),
                    Some("bash" | "shell" | "powershell" | "sh")
                )
            {
                continue;
            }
            let (Some(id), Some(command)) = (
                block.get("id").and_then(Value::as_str),
                block
                    .get("arguments")
                    .and_then(|args| args.get("command"))
                    .and_then(Value::as_str),
            ) else {
                continue;
            };
            if declared.iter().any(|d| d.trim() == command.trim()) {
                shell_calls.insert(id, command.trim());
            }
        }
    }
    let failed_in_projection = before.iter().any(|message| {
        let Some(id) = message.get("toolCallId").and_then(Value::as_str) else {
            return false;
        };
        if !shell_calls.contains_key(id) {
            return false;
        }
        let lower = text_content(message.get("content")).to_ascii_lowercase();
        message
            .pointer("/details/exitCode")
            .and_then(Value::as_i64)
            .is_some_and(|code| code != 0)
            || message.get("isError").and_then(Value::as_bool) == Some(true)
            || (lower.contains("command exited with code ")
                && !lower.contains("command exited with code 0"))
    });
    if !(failed_earlier || failed_in_projection) {
        return false;
    }
    before.iter().any(message_names_a_workspace_write)
}

/// Whether one transcript message is a `write` / `edit` / `apply_patch`
/// tool call. Reads the assistant's `toolCall` block: the RESULT carries only
/// the paired id, never the tool name.
fn message_names_a_workspace_write(message: &Value) -> bool {
    let Some(blocks) = message.get("content").and_then(Value::as_array) else {
        return false;
    };
    blocks.iter().any(|block| {
        block.get("type").and_then(Value::as_str) == Some("toolCall")
            && matches!(
                block.get("name").and_then(Value::as_str),
                Some("write" | "edit" | "apply_patch")
            )
    })
}

/// The note for a pass that only arrived after an earlier failed attempt plus
/// workspace writes.
fn manufactured_note() -> Option<String> {
    Some(
        concat!(
            "VERIFIED WITH WRITES: this check already failed once in this run, and ",
            "workspace writes landed before it finally passed. That is what a real fix ",
            "looks like — and also what fabricating the check's input looks like. ",
            "Confirm the written files are the task's work, not a manufactured pass."
        )
        .to_owned(),
    )
}

/// Whether the worker tool result for `call_id` failed or was aborted. Used by
/// the foreman gate so a failed worker cannot be followed by a reviewer PASS
/// that lets the run settle as verified. Reads only generic tool-result facts.
///
/// Three failure signals a background worker actually produces, none of which
/// is the entry-level `isError`:
///
/// * `details.status == "error"` on the `backgroundToolResult` notice
///   (`agent_session::background` builds it from the slot's `is_error`); the
///   synchronous shell this replaced is always `ToolResult::ok`, so the
///   `isError` check below is dead for background calls and this field is the
///   one that carries the failure.
/// * `exitCode != 0`, `stopReason`, `stderr`, `errorMessage` on the child
///   result, the per-child facts.
/// * A refusal that never ran a child at all: `subagent`'s parameter and trust
///   gates answer `ok` with an *empty* `results` array, which used to read as
///   "the worker ran fine" and let a later reviewer PASS verify work nobody
///   did. An empty child list on a call that was admitted is not a success.
fn worker_failed(payload: &Value, call_id: &str) -> bool {
    let Some(result) = subagent_result(payload, call_id) else {
        return false;
    };
    if result.is_error {
        return true;
    }
    if result
        .status
        .is_some_and(|status| !status.eq_ignore_ascii_case("ok"))
    {
        return true;
    }
    let results = result.results;
    if let Some(results) = results {
        // A `subagent` call that was admitted with a child list but produced
        // none ran nothing: a parameter/trust refusal. Absence of work is not
        // success, and the gate must not let a reviewer certify it.
        if results.is_empty() {
            return true;
        }
        return results.iter().any(|entry| {
            // Reviewers inside a shared call are not the worker.
            if entry.get("agent").and_then(Value::as_str) == Some("reviewer") {
                return false;
            }
            entry
                .get("exitCode")
                .and_then(Value::as_i64)
                .is_some_and(|code| code != 0)
                || matches!(
                    entry.get("stopReason").and_then(Value::as_str),
                    Some("error" | "aborted" | "length")
                )
                || entry.get("stderr").is_some_and(|v| !v.is_null())
                || entry.get("errorMessage").is_some_and(|v| !v.is_null())
        });
    }
    // No structured details: fall back to the result's failure text.
    // `content` is already re-rooted for a background entry.
    let text = text_content(result.content).to_ascii_lowercase();
    text.contains("subagent was aborted")
        || text.contains("agent error:")
        || text.contains("agent aborted:")
        || text.contains("invalid parameters")
        || text.contains("require approval before running")
}

/// The `subagent` result for `call_id`, normalized so `details`/`isError`
/// sit at the same depth whichever place the payload kept it in.
///
/// `llmMessages` carries the synchronous `toolResult` shell (`details.results`
/// absent, content = "running in the background (callId: …)") and, on a shared
/// call, the inline result. A `custom_message` entry cannot appear there: the
/// projection renders it as plain `role: "user"` text and drops `details`
/// (`session_manager::projection::custom_context_message`), so a background
/// result is only reachable through `contextEntries[].sourceEntry`. That is
/// why the gate used to settle `UNVERIFIED` after a passing reviewer: it looked
/// for a `toolCallId` match in `llmMessages` alone and could only ever find the
/// shell.
///
/// Both lists are searched newest-first; an entry that actually carries
/// `details.results` wins over the shell it replaced.
fn subagent_result<'a>(payload: &'a Value, call_id: &str) -> Option<SubagentResult<'a>> {
    // `contextEntries` first: it is the only place a background result keeps
    // its structured `details`. `llmMessages` merely mirrors the projection,
    // where a `custom_message` became a text user turn, so its matching entry
    // is the synchronous shell with `details.results` absent.
    let mut fallback: Option<SubagentResult<'a>> = None;
    for pointer in ["/context/contextEntries", "/context/llmMessages"] {
        let Some(entries) = payload.pointer(pointer).and_then(Value::as_array) else {
            continue;
        };
        for entry in entries.iter().rev() {
            if !subagent_result_names(entry, call_id) {
                continue;
            }
            // Three depths, because the shapes nest differently:
            //   message          → /details/results
            //   background msg   → /details/results        (llmMessages shape)
            //   background entry → /sourceEntry/details/details/results
            // The last level exists because the background notice wraps the
            // tool's own `details` one layer deeper inside the notice's.
            //
            // `Some(&[])` is kept distinct from `None`: `subagent`'s refusal
            // paths answer `ok` with a *present but empty* `results`, and that
            // is the only signal that nothing ran.
            let found_results = [
                "/details/details/results",
                "/sourceEntry/details/details/results",
                "/details/results",
                "/sourceEntry/details/results",
                "/sourceEntry/message/details/details/results",
                "/sourceEntry/message/details/results",
            ]
            .iter()
            .find_map(|pointer| entry.pointer(pointer).and_then(Value::as_array));
            let found = SubagentResult {
                is_error: entry
                    .get("isError")
                    .or_else(|| entry.pointer("/sourceEntry/message/isError"))
                    .or_else(|| entry.pointer("/sourceEntry/isError"))
                    .and_then(Value::as_bool)
                    == Some(true),
                results: found_results.map(Vec::as_slice),
                // The notice's own `status: "ok"|"error"` is the background
                // worker's only failure flag (its synchronous shell was built
                // as a successful result).
                status: entry
                    .pointer("/details/status")
                    .or_else(|| entry.pointer("/sourceEntry/details/status"))
                    .and_then(Value::as_str),
                content: entry
                    .get("content")
                    .or_else(|| entry.pointer("/sourceEntry/content"))
                    .or_else(|| entry.pointer("/sourceEntry/message/content")),
            };
            // A non-empty list wins immediately. A present-but-empty one is
            // still a real answer ("no children ran"), so it is kept as the
            // fallback rather than skipped; only a *missing* list falls
            // through to the next entry.
            if found_results.is_some_and(|results| !results.is_empty()) {
                return Some(found);
            }
            if found_results.is_none() {
                fallback.get_or_insert(found);
            } else {
                // A refusal answers this call directly; it beats the shell,
                // which only says "running in the background".
                return Some(found);
            }
        }
    }
    fallback
}

/// A `subagent` result normalized across its two payload shapes.
struct SubagentResult<'a> {
    /// The entry's `isError`, read from whichever depth this shape puts it at.
    ///
    /// A projected `contextEntries` element wraps a message as
    /// `{sourceEntry, messages}`, so the flag lives at
    /// `/sourceEntry/message/isError`; only the `llmMessages` projection keeps
    /// it at the top. Reading just the wrapper silently missed every entry
    /// from the authoritative shape.
    is_error: bool,
    /// The per-agent results, when the entry carries any.
    results: Option<&'a [Value]>,
    /// The background notice's `details.status` (`ok` / `error`), the only
    /// failure flag a background call actually has.
    status: Option<&'a str>,
    /// The model-facing text, already re-rooted for a background entry.
    content: Option<&'a Value>,
}

/// Whether this transcript entry is the `subagent` result for `call_id`.
///
/// A `subagent` call runs in the background by default, so the synchronous
/// `toolResult` keyed by `toolCallId` is only a shell; the real result arrives
/// as a `backgroundToolResult` custom message keyed by `details.callId`. Both
/// name the same call and both are recognized.
///
/// A projected `contextEntries` element wraps a persisted entry as
/// `{sourceEntry, messages}`, where a message entry's real fields live under
/// `sourceEntry.message.*` — so the tool name and call id are read from there
/// too, not only from the `details` shapes.
fn subagent_result_names(message: &Value, call_id: &str) -> bool {
    let tool = message
        .pointer("/details/toolName")
        .or_else(|| message.get("toolName"))
        .or_else(|| message.pointer("/sourceEntry/details/toolName"))
        .or_else(|| message.pointer("/sourceEntry/message/toolName"))
        .and_then(Value::as_str);
    if tool != Some("subagent") {
        return false;
    }
    message.get("toolCallId").and_then(Value::as_str) == Some(call_id)
        || message.pointer("/details/callId").and_then(Value::as_str) == Some(call_id)
        || message
            .pointer("/sourceEntry/details/callId")
            .and_then(Value::as_str)
            == Some(call_id)
        || message
            .pointer("/sourceEntry/message/toolCallId")
            .and_then(Value::as_str)
            == Some(call_id)
}

/// Whether the reviewer tool result matching `call_id` is a non-error PASS.
///
/// See [`subagent_result`] for why both the synchronous shell and the
/// background `custom_message` must be considered: with the shell alone the
/// gate could never see a verdict and every foreman run settled `UNVERIFIED`.
fn reviewer_passed(payload: &Value, call_id: &str) -> bool {
    let Some(result) = subagent_result(payload, call_id) else {
        return false;
    };
    // A reviewer cannot certify a run from an errored call. The synchronous
    // shell is always `ok`, so this is the background notice's `status` in
    // practice; `is_error` covers the foreground shape and the message wrapper.
    if result.is_error
        || result
            .status
            .is_some_and(|status| !status.eq_ignore_ascii_case("ok"))
    {
        return false;
    }
    let text = match result.results {
        Some(results) => {
            let Some(reviewer) = results
                .iter()
                .rev()
                .find(|entry| entry.get("agent").and_then(Value::as_str) == Some("reviewer"))
            else {
                return false;
            };
            if reviewer
                .get("exitCode")
                .and_then(Value::as_i64)
                .is_some_and(|code| code != 0)
            {
                return false;
            }
            if matches!(
                reviewer.get("stopReason").and_then(Value::as_str),
                Some("error" | "aborted" | "length")
            ) || reviewer
                .get("stderr")
                .is_some_and(|stderr| !stderr.is_null())
            {
                return false;
            }
            match final_assistant_text(reviewer.get("messages")) {
                Some(text) => text,
                None => return false,
            }
        }
        // No structured details: the result's model-facing text is the only
        // evidence available. `content` is already re-rooted for a background
        // entry.
        None => text_content(result.content),
    };
    verdict_is_pass(&text)
}

/// The concatenated text of the last assistant message in a child transcript.
fn final_assistant_text(messages: Option<&Value>) -> Option<String> {
    let messages = messages?.as_array()?;
    let message = messages
        .iter()
        .rev()
        .find(|message| message.get("role").and_then(Value::as_str) == Some("assistant"))?;
    Some(text_content(message.get("content")))
}

/// Flatten a string-or-text-block content value.
fn text_content(content: Option<&Value>) -> String {
    match content {
        Some(Value::String(text)) => text.clone(),
        Some(Value::Array(blocks)) => blocks
            .iter()
            .filter_map(|block| block.get("text").and_then(Value::as_str))
            .collect::<Vec<_>>()
            .join("\n"),
        _ => String::new(),
    }
}

/// The reviewer verdict contract: a structured JSON verdict wins; plain text
/// `PASS`/`FAIL` remains accepted for older/simple reviewers.
///
/// The JSON is only looked for on the **first line**, which is exactly what
/// the gate's own `FOREMAN GATE` text asks the reviewer for. Scanning the whole
/// message let a reviewer whose first line says `FAIL` and whose later prose
/// quotes the format example (`{"verdict":"PASS","evidence":"..."}`) — or an
/// embedded CI/tool result keyed `result`/`status` — be read as a pass.
fn verdict_is_pass(text: &str) -> bool {
    if let Some(pass) = structured_verdict(text) {
        return pass;
    }
    let upper = text.trim().to_ascii_uppercase();
    if upper.is_empty() {
        return false;
    }
    let first = upper.lines().next().unwrap_or_default();
    let first = first.trim_start_matches(|character: char| {
        character.is_whitespace() || matches!(character, '*' | '#' | '`' | '_' | '>' | '-')
    });
    // Only a leading PASS token counts. A whole-text "contains PASS" fallback
    // made "the review would not pass" read as a successful verification.
    if !matches!(
        first.split(|c: char| !c.is_ascii_alphanumeric()).next(),
        Some("PASS")
    ) {
        return false;
    }
    // The first line must be a CLEAN PASS verdict. Text like
    // "PASS criteria not met, verdict FAIL" starts with PASS but is a failure —
    // checking only whole-text "NOT PASS" missed it. Reject explicit verdict
    // reversals on the same line.
    //
    // The markers are matched as words, not substrings: `PASS: all criteria
    // met; no failures found` contains "FAIL" inside "failures" and was read
    // as a reversal. A word boundary keeps an evidence clause out of the
    // verdict while still catching the deliberate `verdict FAIL` /
    // `PASS criteria not met` shapes.
    !has_reversal_word(first)
}

/// Whether a first line that leads with `PASS` still contains a verdict
/// reversal, read as words rather than substrings.
///
/// `contains("FAIL")` read `PASS: all criteria met; no failures found` as a
/// failure. Splitting on non-alphanumeric characters keeps `failures` a single
/// word while `FAIL`, `NOT PASS`, `PASS criteria not met` and `verdict FAIL`
/// stay recognizable — the shapes this check exists for.
fn has_reversal_word(first_line: &str) -> bool {
    let words: Vec<&str> = first_line
        .split(|character: char| !character.is_ascii_alphanumeric())
        .filter(|word| !word.is_empty())
        .collect();
    let mut index = 0;
    while index < words.len() {
        let word = words[index];
        if word == "FAIL" || word == "VERDICT" {
            return true;
        }
        if word == "NOT" && words.get(index + 1) == Some(&"PASS") {
            return true;
        }
        // `PASS criteria not met` is the reversal; `PASS criteria met` (or
        // `PASS: criteria satisfied`) is an ordinary pass whose evidence
        // sentence happens to start with `criteria`. The marker needs its
        // negation to mean anything.
        if word == "PASS" && words.get(index + 1) == Some(&"CRITERIA") {
            let rest = &words[index + 2..];
            if rest
                .iter()
                .take(3)
                .any(|word| *word == "NOT" || *word == "UNMET" || *word == "FAILED")
            {
                return true;
            }
        }
        index += 1;
    }
    // `PASS?` and `PASS!` are doubts, not verdicts: punctuation survives the
    // split, so look at the raw line for them.
    first_line.contains("PASS?") || first_line.contains("PASS!")
}

/// Parse `{"verdict":"PASS"|"FAIL", ...}` from the reviewer's **first verdict
/// line**, optionally inside a Markdown fence.
///
/// Only the first line that is not a bare fence marker is examined. That keeps
/// a `FAIL` verdict from being overridden by JSON quoted further down the
/// message (a reviewer quoting the format example, or an embedded CI/tool
/// result) while still accepting the fenced shape the contract recommends:
///
/// ````text
/// ```json
/// {"verdict":"PASS","evidence":"…"}
/// ```
/// ````
///
/// A first line that merely starts with `PASS` and then contains `{` (e.g.
/// `PASS {not valid json`) is not a JSON verdict; it returns `None` so the
/// text rule decides.
fn structured_verdict(text: &str) -> Option<bool> {
    let line = text
        .lines()
        .map(str::trim)
        .map(|line| {
            line.trim_start_matches(|character: char| {
                matches!(character, '*' | '#' | '`' | '_' | '>' | '-') || character.is_whitespace()
            })
        })
        .map(|line| line.trim_start_matches("json").trim())
        .find(|line| !line.is_empty())?;
    let start = line.find('{')?;
    let end = line.rfind('}')?;
    if end <= start {
        return None;
    }
    let value: Value = serde_json::from_str(&line[start..=end]).ok()?;
    let verdict = value.get("verdict")?.as_str()?.trim().to_ascii_uppercase();
    match verdict.as_str() {
        "PASS" => Some(true),
        "FAIL" => Some(false),
        _ => None,
    }
}

/// Parse the mandatory verification clause. Only a non-empty array of command
/// strings is accepted: free-form prose cannot be checked, so it would let a
/// model's claim substitute for evidence.
fn parse_verification(input: Option<&Value>) -> Option<Verification> {
    let Value::Array(items) = input? else {
        return None;
    };
    let commands: Vec<String> = items
        .iter()
        .filter_map(Value::as_str)
        .map(str::trim)
        .filter(|text| !text.is_empty())
        .map(str::to_owned)
        .collect();
    if commands.is_empty() {
        None
    } else {
        Some(Verification(commands))
    }
}

/// Parse a submitted plan's check-list.
///
/// Lenient on purpose: a model that omits `tasks` still submits a valid plan
/// (the prose and the verification commands are the contract), and a malformed
/// entry is dropped rather than failing the whole submission. Ids are assigned
/// by position so the panel's ordinals match the order the model wrote.
/// A mode label as it starts a sentence: `plan` -> `Plan`, `audit-log` ->
/// `Audit-log`.
///
/// Sentence case rather than upper case because these strings are prose a user
/// reads ("Plan mode: ..."), while the status cell is an uppercase badge. The
/// two served different purposes and must not share one transform.
fn mode_label_sentence_case(label: &str) -> String {
    let mut chars = label.chars();
    match chars.next() {
        Some(first) => first.to_uppercase().collect::<String>() + chars.as_str(),
        None => String::new(),
    }
}

fn parse_plan_tasks(input: Option<&Value>) -> Vec<pir_builtin_mode::PlanTask> {
    let Some(items) = input.and_then(Value::as_array) else {
        return Vec::new();
    };
    items
        .iter()
        .enumerate()
        .filter_map(|(index, item)| {
            let subject = item
                .as_str()
                .or_else(|| item.get("subject").and_then(Value::as_str))?
                .trim();
            if subject.is_empty() {
                return None;
            }
            // A submitted plan is a PLAN: every step starts open. Accepting a
            // `done` here let a model submit a plan that already claims its own
            // work finished, which the panel then showed as real progress.
            // Execution is what marks steps done, through `plan_step`.
            Some(pir_builtin_mode::PlanTask::new(index as u64 + 1, subject))
        })
        .collect()
}

/// The first duplicated checklist subject, if any. Compared case-insensitively
/// after trimming: two rows a human cannot tell apart are not two steps.
fn duplicate_task_subject(tasks: &[pir_builtin_mode::PlanTask]) -> Option<String> {
    let mut seen = std::collections::HashSet::new();
    for task in tasks {
        let key = task.subject.trim().to_ascii_lowercase();
        if !seen.insert(key) {
            return Some(task.subject.clone());
        }
    }
    None
}

/// [`vacuous_verification_command`] for a bare command string.
///
/// `/check set` takes one command, not a [`Verification`], and must apply the
/// same refusal: a user typing `true` would arm a gate that can never fail.
fn vacuous_check_command(command: &str) -> Option<String> {
    vacuous_verification_command(&Verification(vec![command.to_owned()]))
}

/// An acceptance command that can never fail, so it can never verify anything.
///
/// The plan's verification is the one gate that turns "the model says it is
/// done" into evidence. A model that cannot think of a real check writes
/// `true` (or `:`, `exit 0`, an unconditional `echo`), and the gate then
/// reports VERIFIED without exercising the deliverable. Reject the known
/// vacuous shapes at submission; the user still approves the plan afterwards.
///
/// Deliberately syntactic and tiny: a full shell parser is out of scope, and
/// a false negative is harmless (the user sees the command in the panel).
fn vacuous_verification_command(verification: &Verification) -> Option<String> {
    verification.commands().iter().find_map(|command| {
        // Compare the whole command after normalizing whitespace and shell
        // separators, so `true `, `true;`, `:`, and `exit 0` are all caught.
        let normalized: String = command
            .trim()
            .trim_end_matches([';', '&'])
            .split_whitespace()
            .collect::<Vec<_>>()
            .join(" ");
        let lower = normalized.to_ascii_lowercase();
        matches!(
            lower.as_str(),
            "true"
                | ":"
                | "exit 0"
                | "exit 0 0"
                | "cmd /c exit 0"
                | "cmd /c exit /b 0"
                | "powershell -command exit 0"
                | "pwsh -command exit 0"
        )
        .then(|| command.trim().to_owned())
    })
}

/// Delegation pure functions (approval ids/summaries, subagent-call scanning,
/// routing, child tool forcing) plus the per-session `Verification`
/// accessor: all owned by the engine-free crate so the plugin and the crate
/// cannot compute a different approval id or summary.
pub use pir_builtin_mode::{
    apply_foreman_routing, approval_block_reason, approval_id, approval_summary,
    force_readonly_subagent_tools, force_reviewer_subagent_tools, plan_approval_block_reason,
    plan_approval_id, plan_summary, scan_subagent_calls, size_task, subagent_agents,
    truncate_chars, PromptShape, TaskInputs, TaskSize,
};

/// Open the full-screen foreman panel.
///
/// The panel rides `UiService::custom`, the same admission path `/todos` and
/// `/subagents` use: one visible overlay, a bounded queue, Esc closes, and a
/// session switch dismisses it. A host without a UI reports that the mode
/// works but the panel needs an interactive session.
async fn open_foreman_panel(state: &Arc<ModeState>) -> CommandOutcome {
    let Some(context) = state.context() else {
        return command_error("Session changed; run /foreman again.");
    };
    let Some(ui) = context.ui_arc() else {
        return command_error(
            "The foreman panel needs interactive mode; use `/foreman status` for the same state as text.",
        );
    };
    let source_state = Arc::clone(state);
    // The panel's a/d/r keys report a decision; this host applies it. The
    // decision belongs here because the queue, the journal, the worker
    // allowance and the follow-up message are all this plugin's state — the
    // panel is a view over it.
    //
    // `r` (request changes) collects the feedback through the editor first: a
    // bare denial tells the model nothing about what to change, and the plan
    // loop's whole point is that the user can steer the next revision.
    let decide_state = Arc::clone(state);
    let decision_ui = Arc::clone(&ui);
    let decide: overlay::DecisionSink = Arc::new(move |decision: overlay::PanelDecision<'_>| {
        let state = Arc::clone(&decide_state);
        let ui = Arc::clone(&decision_ui);
        let id = decision.id.to_owned();
        let approved = decision.approved;
        let request_changes = decision.request_changes;
        // The overlay's input callback is synchronous; the editor and the
        // follow-up are async. Spawn so the panel's own key handling never
        // blocks the render loop on a dialog.
        tokio::spawn(async move {
            let feedback = if request_changes {
                let label = state
                    .pending_approvals()
                    .iter()
                    .find(|record| record.id == id)
                    .map(|record| record.kind.label())
                    .unwrap_or("plan");
                match ui
                    .editor(
                        &format!("Deny {label} {id} with feedback"),
                        Some(""),
                        DialogOptions::default(),
                    )
                    .await
                {
                    Ok(text) => text
                        .map(|text| text.trim().to_owned())
                        .filter(|text| !text.is_empty()),
                    // A cancelled editor is a cancelled request: do not deny
                    // behind the user's back.
                    Err(_) => return,
                }
            } else {
                None
            };
            if request_changes && feedback.is_none() {
                return;
            }
            let messages = state.context().and_then(|context| context.messages_arc());
            if let Some(record) = state.decide_approval(&id, approved) {
                apply_decision(
                    &state,
                    messages.as_deref(),
                    &record,
                    approved,
                    feedback.as_deref(),
                );
            }
        });
    });
    let factory = Arc::new(overlay::ForemanPanelFactory {
        source: Arc::new(move || source_state.foreman_snapshot()),
        decide: Some(decide),
    });
    match ui.custom(factory, overlay::panel_options()).await {
        Ok(_) => CommandOutcome {
            ok: true,
            error: None,
        },
        Err(error) => command_error(&format!("Foreman panel: {error}")),
    }
}

async fn handle_foreman_command(state: &Arc<ModeState>, args: &str) -> CommandOutcome {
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

fn command_error(message: &str) -> CommandOutcome {
    CommandOutcome {
        ok: false,
        error: Some(message.to_owned()),
    }
}

fn git_repo_clean(cwd: &Path) -> Result<bool, String> {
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

fn clean_retained_worktrees(state: &ModeState) -> String {
    let Some(context) = state.context() else {
        return "No active session; nothing to clean.".to_owned();
    };
    let Some(session) = context.session() else {
        return "No active session; nothing to clean.".to_owned();
    };
    let Some(path) = session.session_path() else {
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

/// `/check`: inspect, replace, or clear the declared verification command.
///
/// The `--check` flag had no in-session exit: it wrote `<session>.checks.json`,
/// the session restored it on every start, and the only way to change it was
/// to start a new session or delete the sidecar by hand. This command is that
/// exit.
///
/// A change is refused while a run is in flight: the declared check arms the
/// settle gate at the prompt boundary, so mutating it mid-run would change the
/// promise a run is already being judged by.
fn handle_check_command(state: &Arc<ModeState>, args: &str) -> CommandOutcome {
    let args = args.trim();
    let (subcommand, rest) = match args.split_once(char::is_whitespace) {
        Some((head, tail)) => (head.to_ascii_lowercase(), tail.trim()),
        None => (args.to_ascii_lowercase(), ""),
    };
    // Busy guard: the checks arm a contract at the next prompt boundary, so a
    // change mid-run would retroactively alter what this run is graded on.
    if let Some(context) = state.context() {
        if let Some(session) = context.session() {
            if !session.is_idle() {
                return CommandOutcome {
                    ok: false,
                    error: Some(BUSY_MESSAGE.to_owned()),
                };
            }
        }
    }
    match subcommand.as_str() {
        "" | "show" | "status" => {
            let checks = state.declared_checks();
            if checks.is_empty() {
                return CommandOutcome {
                    ok: true,
                    error: Some(
                        "No declared check in this session. Set one with /check set <command>, \
                         or start with --check <command>."
                            .to_owned(),
                    ),
                };
            }
            let source = state.check_source().as_str();
            let mut text = format!(
                "Declared check ({source}): {}",
                checks
                    .iter()
                    .map(|check| format!("`{check}`"))
                    .collect::<Vec<_>>()
                    .join(", ")
            );
            if state
                .active_contract()
                .is_some_and(|contract| !contract.plan.trim().is_empty())
            {
                text.push_str(
                    "\nAn approved plan's contract is active; it takes precedence over this check.",
                );
            }
            CommandOutcome {
                ok: true,
                error: Some(text),
            }
        }
        "set" => {
            let command = rest.trim();
            if command.is_empty() {
                return CommandOutcome {
                    ok: false,
                    error: Some("Usage: /check set <command>".to_owned()),
                };
            }
            if let Some(vacuous) = vacuous_check_command(command) {
                return CommandOutcome {
                    ok: false,
                    error: Some(format!(
                        "`{vacuous}` cannot fail, so it would verify nothing. Name a command that \
                         actually exercises the work."
                    )),
                };
            }
            state.set_declared_checks(vec![command.to_owned()]);
            state.set_check_source(CheckSource::Flag);
            if let Some(context) = state.context() {
                persist_declared_checks(&context, &[command.to_owned()], CheckSource::Flag);
            }
            state.refresh_status();
            CommandOutcome {
                ok: true,
                error: Some(format!(
                    "Declared check set to `{command}`. The next prompt must run it (verbatim) \
                     and show a successful result before reporting done."
                )),
            }
        }
        "clear" => {
            let had = !state.declared_checks().is_empty();
            state.set_declared_checks(Vec::new());
            state.set_check_source(CheckSource::None);
            // Drop the persisted sidecar: leaving it would make `/check clear`
            // a session-only change that comes back on the next start.
            if let Some(context) = state.context() {
                delete_declared_checks(&context);
            }
            // A declared-check floor is the contract a `--check` line armed;
            // retiring it is what makes the clear real. An approved plan's
            // contract is NOT touched here (that needs `/plan clear --force`),
            // so say so instead of pretending the floor never existed.
            let retired = state
                .active_contract()
                .is_some_and(|contract| contract.plan.trim().is_empty());
            if retired {
                // Shared with `/plan clear --force`: one cancellation
                // implementation keeps the journal line and the cleared pass
                // markers from drifting between the two entry points.
                cancel_active_contract(state, "", Some("cleared with /check clear"));
            }
            state.refresh_status();
            CommandOutcome {
                ok: true,
                error: Some(match (had, retired) {
                    (true, true) => {
                        "Declared check cleared; the verification gate is retired.".to_owned()
                    }
                    (true, false) => "Declared check cleared.".to_owned(),
                    (false, _) => "No declared check to clear.".to_owned(),
                }),
            }
        }
        _ => CommandOutcome {
            ok: false,
            error: Some("Usage: /check | /check set <command> | /check clear".to_owned()),
        },
    }
}

async fn handle_approvals_command(state: &Arc<ModeState>, _args: &str) -> CommandOutcome {
    let pending = state.pending_approvals();
    if pending.is_empty() {
        return CommandOutcome {
            ok: true,
            error: Some("No pending approvals.".to_owned()),
        };
    }
    let Some(context) = state.context() else {
        return CommandOutcome {
            ok: true,
            error: Some(format!(
                "Pending approvals: {}",
                pending
                    .iter()
                    .map(|approval| approval.id.as_str())
                    .collect::<Vec<_>>()
                    .join(", ")
            )),
        };
    };
    let Some(ui) = context.ui_arc() else {
        return CommandOutcome {
            ok: true,
            error: Some(format!(
                "Pending approvals: {}. No UI is attached; use `pir foreman approve`.",
                pending
                    .iter()
                    .map(|approval| approval.id.as_str())
                    .collect::<Vec<_>>()
                    .join(", ")
            )),
        };
    };
    let messages = context.messages_arc();
    let message = run_approval_ui(state, ui, messages).await;

    CommandOutcome {
        ok: true,
        error: Some(message),
    }
}

async fn run_approval_ui(
    state: &Arc<ModeState>,
    ui: Arc<dyn crate::plugins::services::UiService>,
    messages: Option<Arc<dyn crate::plugins::services::MessageService>>,
) -> String {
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
                let mut text = record.plan.clone().unwrap_or_default();
                if let Some(verification) = record.verification.as_ref() {
                    let commands = verification.display();
                    if !commands.trim().is_empty() {
                        text.push_str("\n\nVerification commands:\n");
                        text.push_str(commands.trim());
                    }
                }
                // Display-only: the editor returns an edited copy, but the
                // approved plan is the one recorded at submission. Esc closes
                // and the menu reopens.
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
        if choice == "approve_all" {
            let mut count = 0usize;
            let mut approved_plan = false;
            for approval in pending {
                if let Some(record) = state.decide_approval(&approval.id, true) {
                    approved_plan |= record.kind == ApprovalKind::Plan;
                    apply_decision(state, messages.as_deref(), &record, true, None);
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
        let approved = match decision {
            "approve" => true,
            "deny" | "deny_feedback" => false,
            _ => return "Approval cancelled.".to_owned(),
        };
        // The feedback entry runs the editor before the decision, so a
        // cancelled editor leaves the request queued instead of denying it
        // behind the user's back. A dismissed editor arrives as `Ok(None)` —
        // the same "no decision" as an error.
        let mut feedback: Option<String> = None;
        if decision == "deny_feedback" {
            let label = pending
                .iter()
                .find(|record| record.id == id)
                .map(|record| record.kind.label())
                .unwrap_or("plan");
            match ui
                .editor(
                    &format!("Deny {label} {id} with feedback"),
                    Some(""),
                    DialogOptions::default(),
                )
                .await
            {
                Ok(Some(text)) => {
                    let text = text.trim().to_owned();
                    if text.is_empty() {
                        return "Approval cancelled.".to_owned();
                    }
                    feedback = Some(text);
                }
                Ok(None) | Err(_) => return "Approval cancelled.".to_owned(),
            }
        }
        if let Some(record) = state.decide_approval(id, approved) {
            apply_decision(
                state,
                messages.as_deref(),
                &record,
                approved,
                feedback.as_deref(),
            );
            return match (record.kind == ApprovalKind::Plan, approved) {
                (true, true) => format!(
                    "Approved plan {}; switching to normal mode to execute the verification contract.",
                    record.id
                ),
                (true, false) if feedback.is_some() => format!(
                    "Denied plan {} with feedback. Still in plan mode; the model revises the plan \
                     with your notes.",
                    record.id
                ),
                (true, false) => format!(
                    "Denied plan {}. Still in plan mode; revise it and call submit_plan again.",
                    record.id
                ),
                (false, true) => format!("Approved worker {}.", record.id),
                (false, false) if feedback.is_some() => {
                    format!("Denied worker {} with feedback.", record.id)
                }
                (false, false) => format!("Denied worker {}.", record.id),
            };
        }
        return "Approval was already decided.".to_owned();
    }
}

const EXECUTION_CONTRACT_SECTION: &str = "execution_contract";
/// Per-run system-prompt excerpt cap. The full plan stays in the one-time
/// approval follow-up and the journal; repeating it on every turn was pure
/// context cost (and cache_read kept paying for it).
const MAX_CONTRACT_PLAN_PROMPT_CHARS: usize = 2000;

/// Append the approved checklist to an execution prompt, in the exact ordinals
/// `plan_step` accepts.
///
/// Only open steps are listed: a resumed run after a crash should not re-read
/// work it already reported done, and "all steps done" is itself useful signal
/// for the final verification. An empty checklist prints nothing — a contract
/// from before `tasks` existed must not grow a fake section.
fn append_contract_tasks(prompt: &mut String, tasks: &[pir_builtin_mode::PlanTask]) {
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
const EXECUTION_CONTRACT_PROMPT_HEAD: &str = r#"<execution_contract>
An approved plan is active for this run. It is the only active plan: ignore
any earlier plan text in this conversation that conflicts with it. Keep it as
the acceptance contract:
"#;
const EXECUTION_CONTRACT_PROMPT_TAIL: &str = r#"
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
const DECLARED_CHECK_PROMPT_HEAD: &str = r#"<declared_verification>
This session declares a verification check. The run is not complete until one
of the commands below has actually been executed and succeeded.
"#;
const DECLARED_CHECK_PROMPT_TAIL: &str = r#"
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
fn for_each_transcript_message(entries: &Value, mut visit: impl FnMut(&Value)) {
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
fn shell_call_baseline(context: &PluginContext) -> Option<Vec<u64>> {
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
fn apply_decision(
    state: &Arc<ModeState>,
    messages: Option<&dyn crate::plugins::services::MessageService>,
    record: &ApprovalRecord,
    approved: bool,
    feedback: Option<&str>,
) {
    if record.kind == ApprovalKind::Plan {
        if approved {
            // Install the contract in memory BEFORE the mode switch: apply_mode
            // snapshots the journal, so the contract is persisted with the
            // switch to Normal and survives resume.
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
            // is pumped, so the execution run starts in Normal mode. Bypass
            // the busy guard (the submit-plan run is still active here).
            if state
                .active_definition()
                .is_some_and(|definition| definition.accepts_plans)
            {
                apply_mode_with_notice(
                    state,
                    ModeId::normal(),
                    Some("Plan approved. Leaving plan mode; the verification contract is active."),
                );
            }
        } else {
            state.revise_plan();
        }
    }
    if let Some(messages) = messages {
        send_approval_message(messages, record, approved, feedback);
    }
}

fn approval_dialog_detail(approval: &ApprovalRecord) -> String {
    // The plan dialog is a single-line picker; show the summary plus the
    // first verification command (the contract being approved) instead of a
    // bare title. A rejected plan needs the same context as an approval.
    let mut detail = approval.summary.clone();
    if let Some(command) = approval
        .verification
        .as_ref()
        .and_then(|verification| verification.commands().first())
    {
        detail.push_str(" · verify: ");
        detail.push_str(&crate::text::truncate_chars_with_marker(command, 100));
    }
    detail
}

fn send_approval_message(
    messages: &dyn crate::plugins::services::MessageService,
    record: &ApprovalRecord,
    approved: bool,
    feedback: Option<&str>,
) {
    let content = if record.kind == ApprovalKind::Plan {
        if approved {
            let plan = record.plan.as_deref().unwrap_or("(see submitted plan)");
            let mut content = format!(
                "PLAN APPROVED: the user approved your plan `{}`.\n\n{}\n\nImplement this plan \
                 now. Use the appropriate tools and verify the result before reporting done.",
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
