//! Bus channel names shared by the `builtin:mode` host and the `plan` plugin.
//!
//! These live here, not in `plan`, because the mode host subscribes/emits them
//! whenever `subagent` is enabled, while the `plan` plugin itself sits behind
//! the `plan` feature. Declaring them in the host keeps a `subagent`-only build
//! compiling; `plan` re-exports them, so `builtin::plan::PLAN_*` still resolves.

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
