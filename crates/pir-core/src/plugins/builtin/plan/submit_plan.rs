//! The `submit_plan` tool, available only in plan mode.
//!
//! It is the model-visible "exit plan mode" surface: the assistant finishes
//! investigation, writes a concrete plan into this tool, and the tool call is
//! intercepted by the mode plugin's `tool_call` gate (which creates the
//! approval record and blocks execution). The tool's own `run` is a defensive
//! fallback for hosts that do not dispatch the gate; the gate is the normal
//! path.

use std::sync::Arc;

use serde_json::{json, Value};

use crate::agent::tool_batch::{ToolExecutionMode, ToolResult};
use crate::agent::tool_execution::BoxFuture;
use crate::agent::AgentTool;

/// Registration name of the plan-submission tool; owned by the engine-free
/// crate (its delegation allowlist names the same tool).
pub(super) use pir_builtin_mode::SUBMIT_PLAN_TOOL;

/// A no-op fallback tool; the real behavior lives in the mode plugin's
/// `tool_call` handler. Keeping a registered native tool means the model sees
/// a normal schema and the gate can intercept it like any other tool.
pub(super) struct SubmitPlanTool;

impl AgentTool for SubmitPlanTool {
    fn name(&self) -> &str {
        SUBMIT_PLAN_TOOL
    }

    fn label(&self) -> &str {
        "Submit plan"
    }

    fn description(&self) -> &str {
        "Submit the finished plan for user approval. Call this when investigation is complete."
    }

    fn parameters(&self) -> Option<Value> {
        Some(json!({
            "type": "object",
            "properties": {
                "plan": {
                    "type": "string",
                    "description": "The concrete plan: ordered steps, files to change, risks, and verification."
                },
                "approach": {
                  "type": "string",
                  "description": "The chosen approach and the alternatives it beat, as shown to the approver."
                },
                "files": {
                  "type": "array",
                  "description": "Files the plan expects to touch, with a one-line change description. Display-only; approval does not apply a patch.",
                  "items": {
                    "type": "object",
                    "properties": {
                      "path": { "type": "string", "minLength": 1 },
                      "change": { "type": "string" }
                    },
                    "required": ["path"]
                  }
                },
                "diff": {
                  "type": "string",
                  "description": "Optional unified-diff preview for the approver. Display-only; it is not applied automatically."
                },
                "verification": {
                  "type": "array",
                  "items": { "type": "string" },
                  "minItems": 1,
                  "description": "REQUIRED execution-time acceptance criteria: one or more \
                                  shell commands. At least one listed command must be executed \
                                  verbatim and succeed before the plan counts as done. Free-form \
                                  prose is not accepted because it cannot be verified."
                },
                "tasks": {
                  "type": "array",
                  "minItems": 1,
                  "description": "REQUIRED ordered checklist of the work. Each subject is one \
                                  deliverable-sized, distinct imperative step; the order is the \
                                  execution order. An investigation task is not a step.",
                  "items": {
                    "type": "object",
                    "properties": {
                      "subject": {
                        "type": "string",
                        "minLength": 1,
                        "description": "One imperative step, short enough to read as a checklist row."
                      },
                      "acceptance": {
                        "type": "string",
                        "description": "Optional verifiable check for THIS step (a command or a concrete observable) the reviewer can confirm."
                      },
                      "status": {
                        "type": "string",
                        "enum": ["pending"],
                        "description": "Optional; always recorded as pending. A plan's steps become done only through plan_step during execution."
                      }
                    },
                    "required": ["subject"]
                  }
                }
            },
            "required": ["plan", "verification", "tasks"]
        }))
    }

    fn execution_mode(&self) -> ToolExecutionMode {
        ToolExecutionMode::Sequential
    }

    fn run(
        &self,
        args: &Value,
        _ctx: &crate::agent::tool_execution::ToolContext,
    ) -> BoxFuture<'static, ToolResult> {
        let plan_len = args
            .get("plan")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .chars()
            .count();
        Box::pin(async move {
            ToolResult::ok(format!(
                "Plan received ({plan_len} chars) but this host has no mode approval gate \
                 active, so nothing was queued for approval. The plan text is only in this \
                 tool result; to submit it for a user decision, run in plan mode with the \
                 builtin:mode plugin loaded."
            ))
        })
    }
}

/// Register the tool on a plugin's registration context, sharing the mode
/// state so the gate can read it (the actual work is done in `on_event`).
pub(super) fn register_submit_plan_tool(
    ctx: &mut crate::plugins::RegistrationContext<'_>,
) -> anyhow::Result<()> {
    ctx.register_tool(Arc::new(SubmitPlanTool));
    Ok(())
}
