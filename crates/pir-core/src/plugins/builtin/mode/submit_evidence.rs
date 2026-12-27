//! The `submit_evidence` tool, available only in a mode with an
//! [`EvidenceSpec`](crate::plugins::mode_registry::EvidenceSpec).
//!
//! It is the model-visible "this run is verified" surface: the assistant
//! gathers evidence, has it judged, and submits the verdict here. The mode
//! plugin's `tool_call` gate validates and records the submission; the tool's
//! own `run` never decides anything (the gate is the normal path, `run` is the
//! defensive fallback for hosts that do not dispatch the gate).

use serde_json::{json, Value};

use crate::agent::tool_batch::{ToolExecutionMode, ToolResult};
use crate::agent::tool_execution::BoxFuture;
use crate::agent::AgentTool;

/// Registration name of the evidence-submission tool; owned by the engine-free
/// crate so a definition can name the same tool in its evidence spec.
pub(super) use pir_builtin_mode::SUBMIT_EVIDENCE_TOOL;

/// A no-op fallback tool; the real behavior lives in the mode plugin's
/// `tool_call` handler, which records the verdict against the worker
/// generation the settle gate checks.
pub(super) struct SubmitEvidenceTool;

impl AgentTool for SubmitEvidenceTool {
    fn name(&self) -> &str {
        SUBMIT_EVIDENCE_TOOL
    }

    fn label(&self) -> &str {
        "Submit evidence"
    }

    fn description(&self) -> &str {
        "Submit the verification verdict for the current work: `pass` only when independent \
         evidence proves the deliverable works, `fail` when it does not. Call this after the \
         judge (reviewer) call has returned."
    }

    fn parameters(&self) -> Option<Value> {
        Some(json!({
            "type": "object",
            "properties": {
                "verdict": {
                    "type": "string",
                    "enum": ["pass", "fail"],
                    "description": "`pass` only with independent evidence the deliverable works; \
                                    `fail` otherwise."
                },
                "summary": {
                    "type": "string",
                    "minLength": 1,
                    "description": "One-paragraph justification: what was actually run or \
                                    inspected and what it proved."
                },
                "checks": {
                    "type": "array",
                    "description": "Optional evidence rows; each names one claim and the tool \
                                    calls that support it.",
                    "items": {
                        "type": "object",
                        "properties": {
                            "claim": {
                                "type": "string",
                                "minLength": 1,
                                "description": "What this row proves (e.g. `cargo test passes`)."
                            },
                            "toolCallIds": {
                                "type": "array",
                                "items": { "type": "string" },
                                "description": "Tool-call ids whose results support the claim."
                            }
                        },
                        "required": ["claim"]
                    }
                }
            },
            "required": ["verdict", "summary"]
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
        let verdict = args
            .get("verdict")
            .and_then(Value::as_str)
            .unwrap_or("fail")
            .to_owned();
        Box::pin(async move { ToolResult::ok(format!("Evidence recorded ({verdict}).")) })
    }
}
