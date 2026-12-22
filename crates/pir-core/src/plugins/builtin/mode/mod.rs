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
    pub(crate) fn as_str(self) -> &'static str {
        match self {
            Self::None => "none",
            Self::Flag => "flag",
            Self::PlannedTask => "planned_task",
        }
    }

    pub(crate) fn from_str(value: &str) -> Self {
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
    pub(crate) fn reason(self) -> &'static str {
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
// Sub-module surfaces: the mode state machine, parser and command layers below
// the facade keep their historical paths; siblings reach them via `super::`.

mod approvals_cmd;
#[allow(unused_imports)] // crate-visible items only
pub(crate) use approvals_cmd::*;
mod check_cmd;
#[allow(unused_imports)] // crate-visible items only
pub(crate) use check_cmd::*;
mod commands;
pub use commands::*;
mod foreman_cmd;
#[allow(unused_imports)] // crate-visible items only
pub(crate) use foreman_cmd::*;
mod persist;
#[allow(unused_imports)] // crate-visible items only
pub(crate) use persist::*;
mod plan_parse;
#[allow(unused_imports)] // crate-visible items only
pub(crate) use plan_parse::*;
mod plugin_agent;
#[allow(unused_imports)] // crate-visible items only
pub(crate) use plugin_agent::*;
mod plugin_impl;
#[allow(unused_imports)] // crate-visible items only
pub(crate) use plugin_impl::*;
mod report_parse;
#[allow(unused_imports)] // crate-visible items only
pub(crate) use report_parse::*;
mod state_0;
#[allow(unused_imports)] // crate-visible items only
pub(crate) use state_0::*;
mod state_1;
#[allow(unused_imports)] // crate-visible items only
pub(crate) use state_1::*;
mod state_2;
#[allow(unused_imports)] // crate-visible items only
pub(crate) use state_2::*;
mod state_3;
#[allow(unused_imports)] // crate-visible items only
pub(crate) use state_3::*;
mod subagent_parse;
#[allow(unused_imports)] // crate-visible items only
pub(crate) use subagent_parse::*;
mod test_seams;
pub use test_seams::*;
mod verdict;
#[allow(unused_imports)] // crate-visible items only
pub(crate) use verdict::*;
mod verification;
pub use verification::*;
mod widgets;
#[allow(unused_imports)] // crate-visible items only
pub(crate) use widgets::*;
