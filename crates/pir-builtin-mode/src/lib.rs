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
pub mod readonly_bash;
pub mod report;
pub mod settings;
pub mod size;

pub use approvals::{ApprovalKind, ApprovalRecord, ApprovalState};
pub use delegation::{
    apply_foreman_routing, approval_block_reason, approval_id, approval_kind_label,
    approval_summary, evidence_procedure, fence_judge_subagent_tools,
    force_readonly_subagent_tools, force_reviewer_subagent_tools, has_named_agent, has_reviewer,
    has_worker, has_worker_other_than, lane_tool_set, plan_approval_block_reason, plan_approval_id,
    plan_summary, scan_subagent_calls, scan_subagent_calls_as, subagent_agents,
    tool_allowed_in_definition, tool_visible_in_definition, truncate_chars, FOREMAN_ALLOWED_TOOLS,
    MEDIUM_LANE_TOOLS, PLAN_ALLOWED_TOOLS, PLAN_CHILD_TOOLS, PLAN_STEP_TOOL, REVIEWER_CHILD_TOOLS,
    SMALL_LANE_TOOLS, SUBMIT_EVIDENCE_TOOL, SUBMIT_PLAN_TOOL, WRITE_CAPABLE_TOOLS,
};
pub use journal::{
    call_id_hash, collect_shell_call_hashes, decide_approval_for_session, journal_path, read_state,
    write_atomic_json, ExecutionContract, ForemanJournal, JournalEvent, JournalState, Verification,
};
pub use mode::{ModeId, Phase, DEFAULT_JUDGE_AGENT, NORMAL_LABEL};
pub use panel::{
    panel_lines, plan_outcome, status_band, ForemanSnapshot, LaneLine, PlanOutcome, PlanTaskLine,
    PlanView, ReportLine, UsageLine, WorkerLine,
};
pub use plan_file::{
    plan_path, PlanDetails, PlanFile, PlanFileEntry, PlanTask, PlanTaskStatus, PLAN_SUFFIX,
    PLAN_VERSION,
};
pub use readonly_bash::readonly_bash_violation;
pub use report::{CheckLine, DeliveryReport, ReviewerLine, Verdict, WorktreeLine};
pub use settings::{ApprovalMode, ModeSettings, RouterMode};
pub use size::{size_task, PromptShape, TaskInputs, TaskSize};
