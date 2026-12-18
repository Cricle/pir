//! Independent, host-neutral mode domain for the `mode` builtin.
//!
//! This crate owns the pure foreman/plan/normal mode state: the mode and phase
//! labels, the approval records and journal replay, the delegation routing and
//! approval-identity helpers, and the mode settings shape. It depends on
//! `pir-plugin-api` and third-party crates only — never on `pir-core`.
//!
//! A host integrates the domain by calling these helpers from its plugin,
//! agent and tool-gate implementations. Session state, tool registration and
//! subagent execution stay host-side.

#![deny(unsafe_code)]

pub mod approvals;
pub mod delegation;
pub mod journal;
pub mod mode;
pub mod panel;
pub mod plan_file;
pub mod report;
pub mod settings;
pub mod size;

pub use approvals::{ApprovalKind, ApprovalRecord, ApprovalState};
pub use delegation::{
    apply_foreman_routing, approval_block_reason, approval_id, approval_kind_label,
    approval_summary, force_readonly_subagent_tools, force_reviewer_subagent_tools, has_reviewer,
    has_worker, lane_tool_set, plan_approval_block_reason, plan_approval_id, plan_summary,
    scan_subagent_calls, subagent_agents, tool_allowed_in_definition, tool_visible_in_definition,
    truncate_chars, FOREMAN_ALLOWED_TOOLS, MEDIUM_LANE_TOOLS, PLAN_ALLOWED_TOOLS, PLAN_CHILD_TOOLS,
    PLAN_STEP_TOOL, REVIEWER_CHILD_TOOLS, SMALL_LANE_TOOLS, SUBMIT_PLAN_TOOL,
};
pub use journal::{
    call_id_hash, collect_shell_call_hashes, decide_approval_for_session, journal_path, read_state,
    write_atomic_json, ExecutionContract, ForemanJournal, JournalEvent, JournalState, Verification,
};
pub use mode::{ModeId, Phase, NORMAL_LABEL};
pub use panel::{
    panel_lines, plan_outcome, status_band, ForemanSnapshot, LaneLine, PlanOutcome, PlanTaskLine,
    PlanView, ReportLine, UsageLine, WorkerLine,
};
pub use plan_file::{plan_path, PlanFile, PlanTask, PlanTaskStatus, PLAN_SUFFIX, PLAN_VERSION};
pub use report::{CheckLine, DeliveryReport, ReviewerLine, Verdict, WorktreeLine};
pub use settings::{ApprovalMode, ModeSettings, RouterMode};
pub use size::{size_task, PromptShape, TaskInputs, TaskSize};

pir_plugin_api::builtin_plugin! {
    plugin = ModePlugin,
    name = pir_plugin_api::builtin_names::MODE,
    factory = new_mode_plugin,
}

/// A protocol-facing shell for a mode plugin that lives in the engine
/// (`builtin:foreman`, `builtin:plan`).
///
/// Their behaviour is engine-side (a mode definition carries an engine prompt
/// builder and tool allowlist), so the engine owns the real `AgentPlugin`. This
/// domain crate still owns the *identity*, because the catalog and the JS face
/// ask every builtin for a `BuiltinPlugin` and must get the right
/// `builtin:<name>` path rather than reusing `builtin:mode` for all three.
pub struct ModeShell {
    info: pir_plugin_api::PluginInfo,
}

impl ModeShell {
    /// A shell answering to `builtin:<name>`.
    pub fn new(name: &str) -> Self {
        Self {
            info: pir_plugin_api::PluginInfo::builtin_replaceable(name),
        }
    }
}

impl pir_plugin_api::BuiltinPlugin for ModeShell {
    fn info(&self) -> &pir_plugin_api::PluginInfo {
        &self.info
    }
}

/// The `builtin:foreman` protocol shell.
pub fn new_foreman_plugin() -> std::sync::Arc<dyn pir_plugin_api::BuiltinPlugin> {
    const FOREMAN_BUILTIN: &str = pir_plugin_api::builtin_names::FOREMAN;
    std::sync::Arc::new(ModeShell::new(FOREMAN_BUILTIN))
}

/// The `builtin:plan` protocol shell.
pub fn new_plan_plugin() -> std::sync::Arc<dyn pir_plugin_api::BuiltinPlugin> {
    const PLAN_BUILTIN: &str = pir_plugin_api::builtin_names::PLAN;
    std::sync::Arc::new(ModeShell::new(PLAN_BUILTIN))
}
