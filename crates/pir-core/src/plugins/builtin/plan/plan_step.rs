//! The `plan_step` tool: the executing run reports plan checklist progress.
//!
//! The plan sidecar (`<session>.plan.json`) is the single source the band, the
//! mode panel and the plan panel all read, so marking a step is a small
//! read-modify-write of that file. The plugin then announces on
//! [`PLAN_PROGRESS_CHANNEL`] so the mode host can repaint the band's
//! `x/y steps` cell without polling.
//!
//! The tool is gated to a session that has an active execution contract: in
//! plan mode, or in a normal session with no approved plan, there is nothing
//! to tick and the call is refused. `builtin:mode` also hides the declaration
//! outside that window, so a well-behaved model never sees it.

use std::sync::{Arc, Weak};

use serde_json::{json, Value};

use crate::agent::tool_batch::{ToolExecutionMode, ToolResult};
use crate::agent::tool_execution::{BoxFuture, ToolContext};
use crate::agent::AgentTool;
use crate::plugins::builtin::plan::{PlanPlugin, PLAN_PROGRESS_CHANNEL};
use pir_builtin_mode::{PlanTaskStatus, PLAN_STEP_TOOL};

/// `plan_step` — update the plan checklist after an approved plan is running.
pub(super) struct PlanStepTool {
    plugin: Weak<PlanPlugin>,
}

impl AgentTool for PlanStepTool {
    fn name(&self) -> &str {
        PLAN_STEP_TOOL
    }

    fn label(&self) -> &str {
        "Update plan step"
    }

    fn description(&self) -> &str {
        "Mark plan checklist steps done or in progress. Call it as you finish each step of the \
         approved plan; the panel and the status band read the same sidecar."
    }

    fn parameters(&self) -> Option<Value> {
        Some(json!({
            "type": "object",
            "properties": {
                "steps": {
                    "type": "array",
                    "minItems": 1,
                    "description": "Steps to update, by the ordinals shown in the plan panel.",
                    "items": {
                        "type": "object",
                        "properties": {
                            "id": {
                                "type": "integer",
                                "minimum": 1,
                                "description": "The step's 1-based ordinal from the submitted plan."
                            },
                            "status": {
                                "type": "string",
                                "enum": ["pending", "in_progress", "done"],
                                "description": "The step's new status."
                            }
                        },
                        "required": ["id", "status"]
                    }
                }
            },
            "required": ["steps"]
        }))
    }

    fn execution_mode(&self) -> ToolExecutionMode {
        ToolExecutionMode::Sequential
    }

    /// Not a default tool: it only makes sense while an approved plan is
    /// executing. `builtin:mode` re-adds it to the active set through
    /// `required_active_tools()` when its execution contract is armed, so a
    /// normal session never sees a plan-progress tool with no plan.
    fn default_active(&self) -> bool {
        false
    }

    fn run(&self, args: &Value, ctx: &ToolContext) -> BoxFuture<'static, ToolResult> {
        let Some(session_file) = ctx
            .session_env
            .as_ref()
            .and_then(|env| env.session_file.clone())
        else {
            return Box::pin(async {
                ToolResult::error(
                    "plan_step needs a session file: this run has no plan sidecar to update.",
                )
            });
        };
        let updates = parse_updates(args);
        if updates.is_empty() {
            return Box::pin(async {
                ToolResult::error(
                    "plan_step requires `steps` as a non-empty array of {id, status} entries.",
                )
            });
        }
        let plugin = self.plugin.clone();
        Box::pin(async move {
            // The gate in `builtin:mode` refuses this call without an approved
            // plan; a host that dispatches tools without that plugin must not
            // let the model rewrite a plan-mode checklist either. The journal is
            // the durable record. Two states count as "an approved plan":
            //
            // - executing: `active_contract` names this plan (normal mode);
            // - just completed: the contract was retired by the verification
            //   gate, and `verification_passed_id` names it. The final
            //   `plan_step` often follows the verification command, and
            //   refusing it left a verified plan reading 1/2 steps forever.
            //
            // A `--check` floor has an empty plan, so it does not count.
            let state = pir_builtin_mode::read_state(&session_file);
            let plan_file =
                pir_builtin_mode::PlanFile::read(&pir_builtin_mode::plan_path(&session_file))
                    .ok()
                    .flatten();
            let approval = plan_file.as_ref().and_then(|plan| plan.approval.as_deref());
            let approved_plan = state.as_ref().is_some_and(|state| {
                state
                    .active_contract
                    .as_ref()
                    .is_some_and(|contract| !contract.plan.trim().is_empty())
                    || approval.is_some_and(|id| {
                        state.verification_passed_id.as_deref() == Some(id)
                            && state.active_contract.is_none()
                    })
            });
            if !approved_plan {
                return ToolResult::error(
                    "plan_step is only available while an approved plan is executing.",
                );
            }
            match apply_step_updates(&session_file, &updates) {
                Ok((done, total, changed)) => {
                    if changed {
                        // Repaint the band from the new sidecar. Absent a
                        // bound plugin (a bare tool call in a test) there is
                        // nothing to notify.
                        if let Some(plugin) = plugin.upgrade() {
                            if let Some(context) = plugin.context() {
                                if let Some(events) = context.events_arc() {
                                    events.emit(PLAN_PROGRESS_CHANNEL, json!({}));
                                }
                            }
                        }
                        ToolResult::ok(format!(
                            "Plan progress recorded: {done}/{total} steps done."
                        ))
                    } else {
                        ToolResult::ok("Plan steps already up to date.")
                    }
                }
                Err(error) => ToolResult::error(error),
            }
        })
    }
}

/// Read the sidecar beside `session_file`, apply `updates`, and write it back.
///
/// Returns `(done, total, changed)`; `changed == false` skips the write. This
/// is the whole side effect of the tool, kept separate so a test can exercise
/// it without a `ToolContext`.
///
/// An id no step carries is an ERROR, not a no-op: a model that sends the
/// wrong ordinal (or the right ordinal for a plan that was revised) must hear
/// "no such step" instead of `Plan steps already up to date`, which read as
/// success and silently lost the update.
pub(super) fn apply_step_updates(
    session_file: &std::path::Path,
    updates: &[(u64, PlanTaskStatus)],
) -> Result<(usize, usize, bool), String> {
    let plan_path = pir_builtin_mode::plan_path(session_file);
    let mut plan = match pir_builtin_mode::PlanFile::read(&plan_path) {
        Ok(Some(plan)) => plan,
        Ok(None) => {
            return Err(format!(
                "No plan of record at {}; nothing to update.",
                plan_path.display()
            ))
        }
        Err(error) => {
            return Err(format!(
                "Cannot read the plan at {}: {error}",
                plan_path.display()
            ))
        }
    };
    let unknown: Vec<u64> = updates
        .iter()
        .map(|(id, _)| *id)
        .filter(|id| !plan.tasks.iter().any(|task| task.id == *id))
        .collect();
    if !unknown.is_empty() {
        let known: Vec<String> = plan
            .tasks
            .iter()
            .map(|task| format!("{} ({})", task.id, task.subject))
            .collect();
        return Err(format!(
            "plan_step got unknown step id(s) {unknown:?}. This plan's steps are: {}.",
            known.join(", ")
        ));
    }
    if !plan.apply_statuses(updates.iter().copied()) {
        let (done, total) = plan.progress();
        return Ok((done, total, false));
    }
    if let Err(error) = plan.write(&plan_path) {
        return Err(format!(
            "Could not write the plan at {}: {error}",
            plan_path.display()
        ));
    }
    // Mirror the checklist into the foreman journal when this session has
    // one, so a replay/resume sees the same progress the sidecar shows. A
    // session without a journal (a bare tool execution in a test) still gets
    // the sidecar write, which is the user-visible source.
    if pir_builtin_mode::journal_path(session_file).exists() {
        if let Ok(mut journal) = pir_builtin_mode::ForemanJournal::open(session_file) {
            let _ = journal.append(
                pir_builtin_mode::JournalEvent::PlanProgress {
                    tasks: plan.tasks.clone(),
                },
                true,
            );
        }
    }
    let (done, total) = plan.progress();
    Ok((done, total, true))
}

/// Parse `steps` into `(id, status)` pairs; malformed entries are dropped.
fn parse_updates(args: &Value) -> Vec<(u64, PlanTaskStatus)> {
    let Some(items) = args.get("steps").and_then(Value::as_array) else {
        return Vec::new();
    };
    items
        .iter()
        .filter_map(|item| {
            let id = item.get("id").and_then(Value::as_u64)?;
            let status = item.get("status").and_then(Value::as_str)?;
            Some((id, PlanTaskStatus::from_label(status)))
        })
        .collect()
}

/// Register the tool on a plugin's registration context.
pub(super) fn register_plan_step_tool(
    ctx: &mut crate::plugins::RegistrationContext<'_>,
    plugin: Weak<PlanPlugin>,
) -> anyhow::Result<()> {
    ctx.register_tool(Arc::new(PlanStepTool { plugin }));
    Ok(())
}

/// Test seam: the tool object, without a host.
#[doc(hidden)]
pub fn plan_step_tool_for_tests() -> Arc<dyn AgentTool> {
    Arc::new(PlanStepTool {
        plugin: Weak::new(),
    })
}

/// Test seam: the pure sidecar update the tool performs.
#[doc(hidden)]
pub fn apply_step_updates_for_tests(
    session_file: &std::path::Path,
    updates: &[(u64, PlanTaskStatus)],
) -> Result<(usize, usize, bool), String> {
    apply_step_updates(session_file, updates)
}
