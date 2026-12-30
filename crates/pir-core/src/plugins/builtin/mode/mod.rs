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
    CustomMessage, DeliverAs, DialogOptions, MessageRenderer, NotifyLevel, SelectOption,
    SendMessageOptions, SendUserMessageOptions, UserContent, WidgetPlacement,
};
use crate::plugins::source::PluginInfo;
use crate::plugins::ShortcutBackend;

mod approvals;
mod approvals_panel;
mod completions;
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

/// The key-driven `/approvals` panel, built over an explicit queue. Exposed so
/// the key map (`a`/`d`/`r`/`w`, `ctrl+a`, Esc) and the plan review section
/// are pinned without a terminal.
#[doc(hidden)]
pub use approvals_panel::approvals_panel_for_tests;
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
    // The seam has no live mode, so it reports with the built-in judge.
    let collected = collect_report_evidence(payload, commands, baseline, "reviewer");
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
pub const PLUGIN_NAME: &str = pir_plugin_api::builtin_names::MODE;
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
pub const GATE_MESSAGE: &str = "FOREMAN GATE: the latest worker has not passed an independent reviewer. Call the `subagent` tool with agent \"reviewer\". For a runnable deliverable, pass its path, working directory, an authorized smoke command, and the expected startup and first execution cycle. If no safe command is available, report the blocker rather than accepting syntax-only evidence. After a passing review, submit the verdict with the `submit_evidence` tool: verdict \"pass\", a one-sentence summary, and one `checks` row per claim, each citing the tool-call ids whose results prove it (a pass with no citation is rejected). The reviewer replies with PASS or FAIL on its first line plus its evidence. If it fails, delegate the fixes with a worker and re-run the reviewer before finishing.";

/// [`GATE_MESSAGE`] with a mode's own judge and submission tool.
///
/// The built-in text names `reviewer` and `submit_evidence`. A mode that
/// declares a different judge must not be sent to `reviewer`: this gate
/// classifies every non-judge agent as a worker, so that call would start a
/// new worker generation and the mode could never verify. Same instruction,
/// the mode's own names.
pub fn gate_message_for(judge_agent: &str, tool: &str) -> String {
    if judge_agent == "reviewer" && tool == pir_builtin_mode::SUBMIT_EVIDENCE_TOOL {
        return GATE_MESSAGE.to_owned();
    }
    format!(
        "EVIDENCE GATE: the latest worker has not been verified. Call the `subagent` tool \
         with agent \"{judge_agent}\" and give it the task's acceptance checklist, the \
         diff or test commands, and, for a runnable deliverable, its path, working directory, \
         an authorized smoke command, and the expected startup and first execution cycle. If \
         no safe command is available, report the blocker rather than accepting syntax-only \
         evidence. After the judge returns with a PASS, submit the verdict with the `{tool}` \
         tool: verdict \"pass\" only when the judge accepted the work, a one-sentence summary, \
         and one `checks` row per claim, each citing the tool-call ids whose results prove it \
         (a pass with no citation is rejected). If it failed, delegate the fixes with a \
         worker and run the judge again before finishing."
    )
}

/// The gate-cap warning: the run may settle, but it is no longer described as
/// verified.
pub const UNVERIFIED_MESSAGE: &str = "FOREMAN UNVERIFIED: the reviewer gate reached its 3-nudge limit. The run may finish, but the result has not been independently verified. Next: send a new message to rework it with a fresh reviewer budget (a new worker delegation resets the gate), or switch to /mode normal to accept the result unverified.";

/// [`UNVERIFIED_MESSAGE`] with a mode's own judge. The built-in text says
/// "FOREMAN" and "reviewer"; a mode with another judge gets the same warning
/// in its own terms. The built-in pair keeps the exact original.
pub fn unverified_message_for(judge_agent: &str) -> String {
    if judge_agent == "reviewer" {
        return UNVERIFIED_MESSAGE.to_owned();
    }
    format!(
        "EVIDENCE UNVERIFIED: the gate for judge \"{judge_agent}\" reached its 3-nudge limit. The \
         run may finish, but the result has not been independently verified. Next: send a new \
         message to rework it with a fresh gate budget (a new worker delegation resets the gate), \
         or switch to /mode normal to accept the result unverified."
    )
}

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

/// [`WORKER_FAILURE_GATE_MESSAGE`] with a mode's own judge.
pub fn worker_failure_message_for(judge_agent: &str) -> String {
    if judge_agent == "reviewer" {
        return WORKER_FAILURE_GATE_MESSAGE.to_owned();
    }
    format!(
        "EVIDENCE GATE: the latest worker call failed or was aborted (error, non-zero exit, or \
         stderr). A judge cannot pass failed work. Delegate a concrete fix to a worker, confirm \
         it succeeds, then run the judge \"{judge_agent}\" again before finishing."
    )
}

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
    if name == pir_plugin_api::builtin_names::SUBAGENT {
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
pub use pir_builtin_mode::evidence_procedure;
pub use pir_builtin_mode::{ModeId, Phase};

/// One `submit_evidence` submission, kept for the settle gate and the
/// delivery report.
///
/// The gate does not trust the text: a `pass` only counts when the judge
/// agent's latest call also succeeded. The summary is carried so the report
/// and the unverified reason can quote what the model claimed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct EvidenceRecord {
    /// Whether the submitted verdict was `pass`.
    pub(crate) pass: bool,
    /// The submitted justification (already trimmed, never empty).
    pub(crate) summary: String,
    /// The evidence rows the model cited, as submitted. The verdicts are
    /// filled in when the settle gate reads the transcript.
    pub(crate) checks: Vec<EvidenceCheck>,
}

/// One cited evidence row: a claim and the tool calls it rests on.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct EvidenceCheck {
    /// What the model says this row proves.
    pub(crate) claim: String,
    /// The tool-call ids the claim cites.
    pub(crate) tool_call_ids: Vec<String>,
    /// Set by the settle gate: `Ok(())` when every cited call exists, did not
    /// error, and ran after the last workspace mutation; otherwise the reason
    /// it does not count. `None` until the gate has read the transcript.
    pub(crate) verdict: Option<Result<(), String>>,
}

impl EvidenceCheck {
    /// Why this check does not back a `pass`, if it does not.
    pub(crate) fn failure(&self) -> Option<&str> {
        match self.verdict.as_ref() {
            Some(Err(reason)) => Some(reason.as_str()),
            _ => None,
        }
    }
}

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
    /// Whether the current run called `submit_plan` (successfully). Reset at
    /// every `before_agent_start`; the prose-fallback nudge reads it.
    plan_submit_seen: AtomicBool,
    /// Prose-fallback nudges sent for the current user prompt. Capped at one
    /// so a model that ignores the nudge cannot loop.
    plan_prose_nudges: AtomicU32,
    /// The newest `submit_evidence` submission for the current worker
    /// generation. Cleared whenever a worker call starts a new generation,
    /// exactly like `review_passed_generation`.
    evidence: RwLock<Option<EvidenceRecord>>,
    /// The evidence judge a restored journal named. Only consulted when the
    /// active mode's definition declares no evidence spec of its own (a
    /// journal written by a plugin this build does not have).
    restored_judge_agent: RwLock<Option<String>>,
    /// Set only when a restored journal carried a `pass` for the current
    /// worker generation. It is the one legitimate case where a settle has
    /// no transcript row for the judge call that justified that pass, so the
    /// gate may accept the journaled verdict on its own. Any live delegation,
    /// submission or mode switch clears it: a live session always needs the
    /// judge's actual result.
    judge_pass_replayed: AtomicBool,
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
    /// Files workers claimed in their delivery text without a persisted write
    /// call (a truncated worker row omits the write; a worker can also write
    /// through `bash`). Rendered in its own "not verified" row.
    reported_files: Vec<String>,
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
/// Returns how many write/edit/apply_patch calls the row's persisted
/// transcript carried: `0` means the record cannot prove a write (the row may
/// be truncated with `messagesOmitted`, or the worker wrote through `bash`).
fn collect_changed_files(row: &Value, files: &mut Vec<String>) -> usize {
    let Some(messages) = row.get("messages").and_then(Value::as_array) else {
        return 0;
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
    let mut recognized = 0usize;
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
                        recognized += 1;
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
    recognized
}

/// File names a worker's own delivery text lists while the persisted record
/// shows no write call for its row.
///
/// A worker row can be persisted truncated (`messagesTruncated` /
/// `messagesOmitted`), which drops the very calls that wrote the files, and a
/// worker can also create files through `bash` (a heredoc or a Python
/// `open(p, "w")`), which no tool-call scan sees. The worker's own text is
/// then the only record left — so it is collected, but into the report's
/// "not verified" row: prose can describe a plan, not a write.
fn collect_reported_files(row: &Value, files: &mut Vec<String>) {
    let text = final_assistant_text(row.get("messages")).unwrap_or_default();
    for token in text.split('`').skip(1).step_by(2) {
        if let Some(name) = reported_file_name(token) {
            push_unique(files, &name);
        }
    }
}

/// A backticked token as a reportable file name, when it plausibly is one:
/// no whitespace or shell punctuation, a known source/doc extension, and a
/// non-empty stem. Only the final path component is kept so `stats.py` and
/// its absolute form dedupe.
fn reported_file_name(token: &str) -> Option<String> {
    let token = token.trim().trim_matches(|c| c == '"' || c == '\'');
    if token.is_empty()
        || token.len() > 160
        || token.contains(|c: char| c.is_whitespace())
        || token.contains(['(', ')', '"', '\'', '<', '>', '|', '*', '=', ':'])
    {
        return None;
    }
    let name = token
        .rsplit(['/', '\\'])
        .next()
        .unwrap_or_default()
        .trim();
    let (stem, extension) = name.rsplit_once('.')?;
    if stem.is_empty() {
        return None;
    }
    const SOURCE_EXTENSIONS: &[&str] = &[
        "py", "rs", "md", "txt", "toml", "json", "yaml", "yml", "js", "mjs", "cjs", "ts",
        "tsx", "jsx", "css", "scss", "html", "htm", "sh", "bash", "bat", "ps1", "c", "h",
        "cc", "cpp", "hpp", "go", "rb", "java", "kt", "swift", "sql", "ini", "cfg", "conf",
        "lock", "xml", "csv", "tsv", "svg", "vue", "svelte", "lua", "php", "pl", "r", "dart",
        "gradle", "mk", "cmake",
    ];
    SOURCE_EXTENSIONS
        .contains(&extension.to_ascii_lowercase().as_str())
        .then(|| name.to_owned())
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
    judge_agent: &str,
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
        // Only the persisted record counts as a change. A worker whose row
        // shows no write call (truncated row, or writes through `bash`) gets
        // its own claim collected separately, labelled unverified, and never
        // the reviewer (a reviewer only reads).
        let wrote = collect_changed_files(row, &mut collected.changed_files);
        if wrote == 0 && agent.as_str() != judge_agent {
            collect_reported_files(row, &mut collected.reported_files);
        }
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
    collected.checks = collect_checks(payload, commands, baseline, judge_agent);
    // Cross-bucket dedupe runs AFTER every row is read, so row order cannot
    // decide whether a genuinely written file also shows as an unverified
    // claim: a claiming row that precedes the row proving the write would
    // otherwise survive (measured: `extra.md` under Changed and again in
    // Reported).
    let changed = &collected.changed_files;
    collected.reported_files.retain(|name| {
        !changed
            .iter()
            .any(|path| path == name || path.ends_with(name.as_str()))
    });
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
    judge_agent: &str,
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
                if pir_builtin_mode::has_worker_other_than(&agents, judge_agent) {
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

/// The position of the last call that could change the workspace in the
/// model's transcript, by the same rule `collect_checks` uses: a shell command,
/// a `write`/`edit`/`apply_patch`, or a `subagent` delegation that carries a
/// worker. `judge_agent` is the active mode's evidence judge, so the judge's
/// own call is not mistaken for a worker.
///
/// Evidence cited from before this position proves nothing about the
/// delivered code: the model could run a check, then edit the file.
fn last_workspace_mutation(payload: &Value, judge_agent: &str) -> Option<usize> {
    let messages = payload
        .pointer("/context/llmMessages")
        .or_else(|| payload.pointer("/context/contextMessages"))
        .and_then(Value::as_array)?;
    let mut last_mutation = None;
    for (index, message) in messages.iter().enumerate() {
        let Some(blocks) = message.get("content").and_then(Value::as_array) else {
            continue;
        };
        for block in blocks {
            if block.get("type").and_then(Value::as_str) != Some("toolCall") {
                continue;
            }
            match block.get("name").and_then(Value::as_str) {
                Some("bash" | "shell" | "powershell" | "sh" | "write" | "edit" | "apply_patch") => {
                    last_mutation = Some(index)
                }
                Some("subagent") => {
                    let agents = block
                        .get("arguments")
                        .map(subagent_agents)
                        .unwrap_or_default();
                    if pir_builtin_mode::has_worker_other_than(&agents, judge_agent) {
                        last_mutation = Some(index);
                    }
                }
                _ => {}
            }
        }
    }
    last_mutation
}

/// What the transcript says about one tool-call id, for the evidence gate.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum CitedCall {
    /// The assistant made this call and its result is in the transcript.
    Present {
        /// Whether the result reports an error or a non-zero exit.
        failed: bool,
        /// The message index the result sits at.
        position: usize,
    },
    /// The call has no result yet: a background call's synchronous result is
    /// only a "running in the background" shell, and the real outcome has not
    /// arrived. This is NOT a pass.
    Pending,
    /// No assistant call with this id exists.
    Missing,
}

/// Look up one cited tool-call id in the settle payload.
///
/// A background call (`details.background == true`) answers with a
/// successful-looking placeholder whose text only says it is running; the real
/// outcome arrives later as a `backgroundToolResult` custom message, whose
/// structured form survives the projection only in
/// `contextEntries[].sourceEntry`. Reading the placeholder as a result is how
/// a cited background command could pass without ever finishing, so the
/// placeholder is treated as "no result here" and the real entry is searched
/// for by `details.callId`.
fn cited_call(payload: &Value, call_id: &str) -> CitedCall {
    let is_placeholder = |message: &Value| {
        message
            .pointer("/details/background")
            .and_then(Value::as_bool)
            == Some(true)
    };
    let failed_result = |message: &Value| -> bool {
        if message.get("isError").and_then(Value::as_bool) == Some(true) {
            return true;
        }
        let structured_exit = message
            .pointer("/structuredContent/exit_code")
            .and_then(Value::as_i64)
            .or_else(|| message.pointer("/details/exitCode").and_then(Value::as_i64));
        if structured_exit.is_some_and(|code| code != 0) {
            return true;
        }
        let text = text_content(message.get("content")).to_ascii_lowercase();
        ["command failed", "command aborted", "command timed out"]
            .iter()
            .any(|marker| text.contains(marker))
            || (structured_exit.is_none()
                && text.contains("command exited with code ")
                && !text.contains("command exited with code 0"))
    };
    let messages = payload
        .pointer("/context/llmMessages")
        .or_else(|| payload.pointer("/context/contextMessages"))
        .and_then(Value::as_array);
    // The assistant call must exist: a result with no matching call is not
    // evidence the model produced.
    let Some(messages) = messages else {
        return CitedCall::Missing;
    };
    let called = messages.iter().any(|message| {
        message
            .get("content")
            .and_then(Value::as_array)
            .is_some_and(|blocks| {
                blocks.iter().any(|block| {
                    block.get("type").and_then(Value::as_str) == Some("toolCall")
                        && block.get("id").and_then(Value::as_str) == Some(call_id)
                })
            })
    });
    if !called {
        return CitedCall::Missing;
    }
    for (position, message) in messages.iter().enumerate() {
        if message.get("toolCallId").and_then(Value::as_str) != Some(call_id) {
            continue;
        }
        if is_placeholder(message) {
            break;
        }
        return CitedCall::Present {
            failed: failed_result(message),
            position,
        };
    }
    // No settled result in the message list: look for the background outcome.
    if let Some(entries) = payload
        .pointer("/context/contextEntries")
        .and_then(Value::as_array)
    {
        for entry in entries.iter().rev() {
            let details = entry
                .pointer("/sourceEntry/details")
                .or_else(|| entry.pointer("/details"));
            let Some(details) = details else {
                continue;
            };
            let names_call = details.get("callId").and_then(Value::as_str) == Some(call_id)
                || entry
                    .pointer("/sourceEntry/details/callId")
                    .and_then(Value::as_str)
                    == Some(call_id);
            if !names_call {
                continue;
            }
            let status = details.get("status").and_then(Value::as_str);
            let failed = status.is_some_and(|status| !status.eq_ignore_ascii_case("ok"))
                || entry
                    .pointer("/sourceEntry/message/isError")
                    .and_then(Value::as_bool)
                    == Some(true);
            return CitedCall::Present {
                failed,
                position: usize::MAX,
            };
        }
    }
    CitedCall::Pending
}

/// Grade every cited check of a submission against the transcript. A check
/// passes only when each of its cited calls exists, did not error, and
/// produced its result after the last workspace mutation.
fn grade_evidence_checks(payload: &Value, checks: &mut [EvidenceCheck], judge_agent: &str) {
    let last_mutation = last_workspace_mutation(payload, judge_agent);
    for check in checks {
        let mut failure = None;
        for call_id in &check.tool_call_ids {
            let reason = match cited_call(payload, call_id) {
                CitedCall::Missing => Some(format!("`{call_id}` is not a tool call in this run")),
                CitedCall::Pending => Some(format!(
                    "`{call_id}` has no finished result yet (it is still running in the \
                     background)"
                )),
                CitedCall::Present { failed: true, .. } => {
                    Some(format!("`{call_id}` ended in an error"))
                }
                CitedCall::Present {
                    failed: false,
                    position,
                } => last_mutation
                    .filter(|mutation| *mutation > position)
                    .map(|_| {
                        format!(
                            "`{call_id}` ran before the last change to the workspace, so it \
                             does not describe the delivered work"
                        )
                    }),
            };
            if reason.is_some() {
                failure = reason;
                break;
            }
        }
        if failure.is_none() && check.tool_call_ids.is_empty() {
            failure = Some("cites no tool calls".to_owned());
        }
        check.verdict = Some(failure.map_or(Ok(()), Err));
    }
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
mod submit_evidence;
#[allow(unused_imports)] // crate-visible items only
pub(crate) use submit_evidence::*;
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
mod render;
#[allow(unused_imports)] // glob re-export keeps each item's own visibility
pub use render::*;
mod mode_commands;
#[allow(unused_imports)] // glob re-export keeps each item's own visibility
pub use mode_commands::*;
mod sidecar;
#[allow(unused_imports)] // glob re-export keeps each item's own visibility
pub use sidecar::*;
mod evidence;
#[allow(unused_imports)] // glob re-export keeps each item's own visibility
pub use evidence::*;
mod foreman;
#[allow(unused_imports)] // glob re-export keeps each item's own visibility
pub use foreman::*;

/// The last assistant text in an `agent_end` payload (`messages` is the
/// run's new-messages list; assistant entries carry `content` blocks).
fn last_assistant_text(messages: Option<&Value>) -> Option<String> {
    for message in messages?.as_array()?.iter().rev() {
        if message.get("role").and_then(Value::as_str) != Some("assistant") {
            continue;
        }
        let content = message.get("content")?;
        let mut text = String::new();
        if let Some(blocks) = content.as_array() {
            for block in blocks {
                if block.get("type").and_then(Value::as_str) == Some("text") {
                    if let Some(part) = block.get("text").and_then(Value::as_str) {
                        text.push_str(part);
                        text.push('\n');
                    }
                }
            }
        } else if let Some(part) = content.as_str() {
            text.push_str(part);
        }
        if !text.trim().is_empty() {
            return Some(text);
        }
    }
    None
}

/// A deliberately conservative "this looks like a plan" test: a question or
/// a one-line status must not trigger the nudge, while an enumerated plan
/// with plan vocabulary does.
fn looks_like_plan(text: &str) -> bool {
    let lower = text.to_ascii_lowercase();
    let plan_words = lower.contains("plan")
        || lower.contains("step")
        || lower.contains("implement")
        || text.contains("计划")
        || text.contains("步骤");
    if !plan_words {
        return false;
    }
    if lower.contains("plan:") || text.contains("计划：") || text.contains("计划:") {
        return true;
    }
    let numbered = text
        .lines()
        .filter(|line| {
            let trimmed = line.trim_start();
            trimmed.starts_with("1.") || trimmed.starts_with("2.") || trimmed.starts_with("3.")
        })
        .count();
    numbered >= 2 && text.lines().count() >= 4
}

#[cfg(test)]
mod report_evidence_tests {
    use super::*;

    fn subagent_payload(row: Value) -> Value {
        serde_json::json!({
            "context": {"llmMessages": [
                {
                    "role": "toolResult",
                    "toolCallId": "call-sub",
                    "toolName": "subagent",
                    "isError": false,
                    "details": {"results": [row]}
                }
            ]}
        })
    }

    /// ACC2-F7: a truncated worker row omits the calls that wrote the files
    /// (`messagesTruncated` / `messagesOmitted`), so the persisted scan finds
    /// nothing. The worker's own delivered file list must still surface — in
    /// the unverified bucket, never as `Changed:`.
    #[test]
    fn a_truncated_worker_row_reports_claimed_files_as_not_verified() {
        let row = serde_json::json!({
            "agent": "worker",
            "task": "build it",
            "exitCode": 0,
            "messagesTruncated": true,
            "messagesOmitted": 8,
            "messages": [
                {"role": "user", "content": [{"type": "text", "text": "build"}]},
                {"role": "assistant", "content": [{"type": "text", "text":
                    "## Files Changed\n- `stats.py` — new\n- `test_stats.py` — new\n- `README.md` — docs"}]}
            ]
        });
        let collected = collect_report_evidence(&subagent_payload(row), &[], None, "reviewer");
        assert!(
            collected.changed_files.is_empty(),
            "{:?}",
            collected.changed_files
        );
        assert_eq!(
            collected.reported_files,
            vec!["stats.py", "test_stats.py", "README.md"]
        );
    }

    /// A claimed path that does not exist is still only a claim: it lands in
    /// the unverified bucket and never in `Changed:`.
    #[test]
    fn a_claimed_file_that_does_not_exist_stays_unverified() {
        let row = serde_json::json!({
            "agent": "worker",
            "task": "plan it",
            "exitCode": 0,
            "messages": [
                {"role": "assistant", "content": [{"type": "text", "text":
                    "I would create `ghost_dir/ghost.py` next."}]}
            ]
        });
        let collected = collect_report_evidence(&subagent_payload(row), &[], None, "reviewer");
        assert!(collected.changed_files.is_empty());
        assert_eq!(collected.reported_files, vec!["ghost.py"]);
    }

    /// The persisted record still wins: a row with a real write call is
    /// `Changed:` and does not also appear as an unverified claim.
    #[test]
    fn a_recorded_worker_write_counts_as_changed_only() {
        let row = serde_json::json!({
            "agent": "worker",
            "task": "write it",
            "exitCode": 0,
            "messages": [
                {"role": "assistant", "content": [
                    {"type": "toolCall", "id": "w1", "name": "write",
                     "arguments": {"path": "src/a.rs", "content": "fn a() {}"}}
                ]},
                {"role": "toolResult", "toolCallId": "w1", "toolName": "write", "isError": false,
                 "content": [{"type": "text", "text": "wrote"}]},
                {"role": "assistant", "content": [{"type": "text", "text":
                    "Created `src/a.rs`."}]}
            ]
        });
        let collected = collect_report_evidence(&subagent_payload(row), &[], None, "reviewer");
        assert_eq!(collected.changed_files, vec!["src/a.rs"]);
        assert!(
            collected.reported_files.is_empty(),
            "{:?}",
            collected.reported_files
        );
    }

    /// A reviewer only reads: its text must never populate either file row.
    #[test]
    fn a_reviewer_row_never_reports_files() {
        let row = serde_json::json!({
            "agent": "reviewer",
            "task": "review it",
            "exitCode": 0,
            "messages": [
                {"role": "assistant", "content": [{"type": "text", "text":
                    "PASS\nRead `stats.py` and `README.md`."}]}
            ]
        });
        let collected = collect_report_evidence(&subagent_payload(row), &[], None, "reviewer");
        assert!(collected.changed_files.is_empty());
        assert!(collected.reported_files.is_empty());
    }

    /// Row order must not decide the bucket: a claiming row that comes BEFORE
    /// the row proving the write still must not list the written file as an
    /// unverified claim (measured: `extra.md` in both rows).
    #[test]
    fn a_claim_before_the_recorded_write_is_deduped_from_the_unverified_bucket() {
        let claiming = serde_json::json!({
            "agent": "worker",
            "task": "plan",
            "exitCode": 0,
            "messages": [
                {"role": "assistant", "content": [{"type": "text", "text":
                    "I will create `extra.md` and `only_claimed.md`."}]}
            ]
        });
        let writer = serde_json::json!({
            "agent": "worker",
            "task": "write",
            "exitCode": 0,
            "messages": [
                {"role": "assistant", "content": [
                    {"type": "toolCall", "id": "w1", "name": "write",
                     "arguments": {"path": "extra.md", "content": "x"}}
                ]},
                {"role": "toolResult", "toolCallId": "w1", "toolName": "write", "isError": false,
                 "content": [{"type": "text", "text": "ok"}]},
                {"role": "assistant", "content": [{"type": "text", "text": "Wrote `extra.md`."}]}
            ]
        });
        let payload = serde_json::json!({
            "context": {"llmMessages": [
                {
                    "role": "toolResult",
                    "toolCallId": "call-sub",
                    "toolName": "subagent",
                    "isError": false,
                    "details": {"results": [claiming, writer]}
                }
            ]}
        });
        let collected = collect_report_evidence(&payload, &[], None, "reviewer");
        assert_eq!(collected.changed_files, vec!["extra.md"]);
        assert_eq!(collected.reported_files, vec!["only_claimed.md"]);
    }
}
