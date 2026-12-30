//! Agent-to-agent messaging: the two tools behind the parent ↔ child
//! conversation.
//!
//! The subagent tool's child has always been a full ephemeral
//! [`crate::agent_session::AgentSession`], but its handle never left the
//! `run_child` future, so neither side could reach the other once the run
//! started. These two tools close that loop:
//!
//! - [`SendToAgentTool`] — the PARENT's side. It resolves a live child on the
//!   activity board and calls that child session's own `steer`/`follow_up`
//!   queue, so the instruction lands at the child's next turn boundary
//!   without blocking the parent's turn.
//! - [`SendToParentTool`] — the CHILD's side. The child session receives this
//!   tool through [`super::child::ChildRunInputs::parent_session`] and calls
//!   the parent's `steer`/`follow_up`, so a child can report progress or ask a
//!   question while the parent is still running.
//!
//! Both are fire-and-forget by contract: the receiving side sees a normal
//! queued user message, so no new delivery machinery exists. Every exchange is
//! recorded on the run's board (`SubagentActivity::note_chat`), which is what
//! the full-screen view renders as the coordination thread — the messages are
//! visibly not model turns.

use super::*;

/// Marker the parent sets on a `pir rpc` child so it registers the process
/// report tool, plus the marker line its stderr uses for the reverse channel.
pub const PROCESS_REPORT_ENV: &str = "PIR_SUBAGENT_REPORT";
pub const PROCESS_RUN_ID_ENV: &str = "PIR_SUBAGENT_RUN_ID";
pub const PROCESS_REPORT_PREFIX: &str = "PIR_SUBAGENT_REPORT ";

/// Steer vs follow-up, parsed from the tools' `delivery` argument.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Delivery {
    /// Delivered before the receiver's next model request: the sender can
    /// still change what the receiver is doing this run. Default.
    Steer,
    /// Delivered once the receiver would otherwise stop.
    FollowUp,
}

impl Delivery {
    fn parse(value: Option<&str>) -> Result<Self, String> {
        match value {
            None | Some("steer") => Ok(Self::Steer),
            Some("followUp") | Some("follow_up") => Ok(Self::FollowUp),
            Some(other) => Err(format!(
                "Invalid delivery: \"{other}\". Expected \"steer\" or \"followUp\"."
            )),
        }
    }

    fn as_str(self) -> &'static str {
        match self {
            Self::Steer => "steer",
            Self::FollowUp => "followUp",
        }
    }
}

/// The message text, trimmed; an empty body is refused rather than queued
/// (an empty prompt would burn a receiver turn on nothing).
fn message_text(args: &JsonValue) -> Result<String, String> {
    let text = args
        .get("message")
        .or_else(|| args.get("text"))
        .and_then(JsonValue::as_str)
        .unwrap_or_default()
        .trim();
    if text.is_empty() {
        return Err("Missing `message`: send the text the other agent should read.".to_owned());
    }
    Ok(text.to_owned())
}

// ---------------------------------------------------------------------------
// Parent → child
// ---------------------------------------------------------------------------

/// The parent's tool for talking to a running subagent.
pub struct SendToAgentTool {
    activity: Arc<super::activity::SubagentActivity>,
    description: String,
}

impl SendToAgentTool {
    pub fn new(activity: Arc<super::activity::SubagentActivity>) -> Self {
        Self {
            activity,
            description: send_to_agent_description(),
        }
    }
}

fn send_to_agent_description() -> String {
    "Send a message to a running subagent.\n\
     Use it to steer work in progress: hand over a constraint you learned, \
     correct a wrong assumption, or ask for a status report. The message is \
     queued on the subagent's own session and lands at its next turn boundary \
     (delivery: \"steer\", the default) or once it would otherwise stop \
     (delivery: \"followUp\"). This returns immediately — the subagent's reply \
     is not the tool result; it arrives as the subagent's own report, either \
     through its `send_to_parent` tool or in its final result.\n\
     Target a run with `runId` (the `#N` in the run list), or an agent name \
     with `agent` when exactly one run of that agent is live."
        .to_owned()
}

impl AgentTool for SendToAgentTool {
    fn name(&self) -> &'static str {
        "send_to_agent"
    }

    fn description(&self) -> &str {
        &self.description
    }

    fn parameters(&self) -> Option<JsonValue> {
        Some(serde_json::json!({
            "type": "object",
            "properties": {
                "runId": {
                    "type": "number",
                    "description": "The subagent run to message (the `#N` from the run list)."
                },
                "agent": {
                    "type": "string",
                    "description": "Agent name, used when exactly one live run of that agent exists."
                },
                "message": {
                    "type": "string",
                    "description": "The text the subagent should read."
                },
                "delivery": {
                    "type": "string",
                    "enum": ["steer", "followUp"],
                    "description": "steer (default) lands before the subagent's next model request; followUp lands once it would otherwise stop."
                }
            },
            "required": ["message"]
        }))
    }

    fn run(&self, args: &JsonValue, _ctx: &ToolContext) -> BoxFuture<'static, ToolResult> {
        let args = args.clone();
        let activity = Arc::clone(&self.activity);
        Box::pin(async move {
            let text = match message_text(&args) {
                Ok(text) => text,
                Err(error) => return ToolResult::error(error),
            };
            let delivery = match Delivery::parse(args.get("delivery").and_then(JsonValue::as_str)) {
                Ok(delivery) => delivery,
                Err(error) => return ToolResult::error(error),
            };
            let run_id = args.get("runId").and_then(JsonValue::as_u64);
            let agent = args.get("agent").and_then(JsonValue::as_str);
            if run_id.is_none() && agent.is_none() {
                return ToolResult::error(
                    "Missing target: pass `runId` (the `#N` from the run list) or `agent`."
                        .to_owned(),
                );
            }
            let Some(child) = activity.live_child(run_id, agent) else {
                return ToolResult::error(format!(
                    "No live subagent matched {}. A run that already settled cannot receive \
                     messages; `/subagents` lists what is running.",
                    match (run_id, agent) {
                        (Some(id), _) => format!("run #{id}"),
                        (_, Some(name)) => format!("agent \"{name}\""),
                        _ => "that target".to_owned(),
                    }
                ));
            };
            let Some(disposition) = child.send(&text, delivery == Delivery::Steer) else {
                return ToolResult::error(format!(
                    "Subagent #{} ({}) settled before the message could be delivered.",
                    child.run_id, child.agent
                ));
            };
            activity.note_chat(child.run_id, "parent", delivery.as_str(), &text);
            ToolResult {
                content: format!(
                    "Sent to subagent #{} ({}): {} — {}. The reply arrives through the \
                     subagent's own report, not this tool.",
                    child.run_id,
                    child.agent,
                    delivery.as_str(),
                    disposition_word(disposition)
                ),
                images: Vec::new(),
                details: Some(serde_json::json!({
                    "runId": child.run_id,
                    "agent": child.agent,
                    "delivery": delivery.as_str(),
                })),
                structured_content: None,
                is_error: false,
                blocked: false,
                terminate: false,
            }
        })
    }
}

fn disposition_word(disposition: crate::agent_session::Disposition) -> &'static str {
    use crate::agent_session::Disposition;
    match disposition {
        Disposition::Started => "started",
        Disposition::Handled => "delivered now",
        Disposition::Queued => "queued",
    }
}

// ---------------------------------------------------------------------------
// Process child -> parent
// ---------------------------------------------------------------------------

/// The child half of the reverse channel for `executor: "process"`.
///
/// A process child has no parent `AgentSession` handle, so it cannot queue
/// onto it directly. Instead it writes one marked JSON line to stderr; the
/// parent's stderr drain parses the marker and calls its own `steer` /
/// `follow_up`. stderr is already drained for diagnostics, so this adds no
/// pipe and cannot corrupt the RPC stdout channel.
pub struct ProcessSendToParentTool {
    run_id: u64,
}

impl ProcessSendToParentTool {
    pub fn new(run_id: u64) -> Self {
        Self { run_id }
    }
}

impl AgentTool for ProcessSendToParentTool {
    fn name(&self) -> &'static str {
        "send_to_parent"
    }

    fn description(&self) -> &str {
        "Send a message to the parent agent while you are still running.\n\
         The parent receives it at its next turn boundary (delivery: \"steer\", \
         the default) or once it would otherwise stop (delivery: \"followUp\"). \
         This returns immediately; your final result still arrives when you finish."
    }

    fn parameters(&self) -> Option<JsonValue> {
        Some(serde_json::json!({
            "type": "object",
            "properties": {
                "message": {
                    "type": "string",
                    "description": "The text the parent agent should read."
                },
                "delivery": {
                    "type": "string",
                    "enum": ["steer", "followUp"],
                    "description": "steer (default) lands before the parent's next model request; followUp lands once it would otherwise stop."
                }
            },
            "required": ["message"]
        }))
    }

    fn run(&self, args: &JsonValue, _ctx: &ToolContext) -> BoxFuture<'static, ToolResult> {
        let args = args.clone();
        let run_id = self.run_id;
        Box::pin(async move {
            let text = match message_text(&args) {
                Ok(text) => text,
                Err(error) => return ToolResult::error(error),
            };
            let delivery = match Delivery::parse(args.get("delivery").and_then(JsonValue::as_str)) {
                Ok(delivery) => delivery,
                Err(error) => return ToolResult::error(error),
            };
            let line = serde_json::json!({
                "runId": run_id,
                "kind": delivery.as_str(),
                "text": text,
            })
            .to_string();
            if crate::coding_agent::output::write_stderr_line(&format!(
                "{PROCESS_REPORT_PREFIX}{line}"
            ))
            .is_err()
            {
                return ToolResult::error(
                    "The parent report channel is closed; put this in your final result."
                        .to_owned(),
                );
            }
            ToolResult {
                content: format!(
                    "Sent to the parent agent: {} — your final result still arrives when you finish.",
                    delivery.as_str()
                ),
                images: Vec::new(),
                details: Some(serde_json::json!({
                    "runId": run_id,
                    "delivery": delivery.as_str(),
                })),
                structured_content: None,
                is_error: false,
                blocked: false,
                terminate: false,
            }
        })
    }
}

// ---------------------------------------------------------------------------
// Child → parent
// ---------------------------------------------------------------------------

/// The child's tool for reporting back to the parent mid-run.
pub struct SendToParentTool {
    run_id: u64,
    activity: Arc<super::activity::SubagentActivity>,
    parent: Option<Arc<crate::agent_session::AgentSession>>,
    description: String,
}

impl SendToParentTool {
    pub fn new(
        run_id: u64,
        activity: Arc<super::activity::SubagentActivity>,
        parent: Option<Arc<crate::agent_session::AgentSession>>,
    ) -> Self {
        Self {
            run_id,
            activity,
            parent,
            description: send_to_parent_description(),
        }
    }
}

fn send_to_parent_description() -> String {
    "Send a message to the parent agent while you are still running.\n\
     Use it when the parent needs to know something before you finish: a \
     blocking question, a constraint that invalidates part of the task, or a \
     finding that should not wait for your final report. The message is queued \
     on the parent's session and lands at its next turn boundary (delivery: \
     \"steer\", the default) or once it would otherwise stop \
     (delivery: \"followUp\"). This returns immediately; the parent's answer, \
     if any, reaches you as `send_to_agent` input in a later turn.\n\
     Your final result is still delivered when you finish — this tool is for \
     information the parent needs sooner."
        .to_owned()
}

impl AgentTool for SendToParentTool {
    fn name(&self) -> &'static str {
        "send_to_parent"
    }

    fn description(&self) -> &str {
        &self.description
    }

    fn parameters(&self) -> Option<JsonValue> {
        Some(serde_json::json!({
            "type": "object",
            "properties": {
                "message": {
                    "type": "string",
                    "description": "The text the parent agent should read."
                },
                "delivery": {
                    "type": "string",
                    "enum": ["steer", "followUp"],
                    "description": "steer (default) lands before the parent's next model request; followUp lands once it would otherwise stop."
                }
            },
            "required": ["message"]
        }))
    }

    fn run(&self, args: &JsonValue, _ctx: &ToolContext) -> BoxFuture<'static, ToolResult> {
        let args = args.clone();
        let run_id = self.run_id;
        let activity = Arc::clone(&self.activity);
        let parent = self.parent.clone();
        Box::pin(async move {
            let text = match message_text(&args) {
                Ok(text) => text,
                Err(error) => return ToolResult::error(error),
            };
            let delivery = match Delivery::parse(args.get("delivery").and_then(JsonValue::as_str)) {
                Ok(delivery) => delivery,
                Err(error) => return ToolResult::error(error),
            };
            let Some(parent) = parent else {
                return ToolResult::error(
                    "No live parent session: this run was started without one, so there is \
                     nobody to message. Put the information in your final result instead."
                        .to_owned(),
                );
            };
            let delivery_text = format!("[subagent #{run_id}] {text}");
            let disposition = if delivery == Delivery::Steer {
                parent.steer(&delivery_text)
            } else {
                parent.follow_up(&delivery_text)
            };
            // Record the untagged text on the run board (the transcript
            // receives the tagged copy above, so the parent model can tell a
            // child report from a user instruction).
            activity.note_chat(run_id, "child", delivery.as_str(), &text);
            ToolResult {
                content: format!(
                    "Sent to the parent agent: {} — {}. Your final result still arrives \
                     when you finish.",
                    delivery.as_str(),
                    disposition_word(disposition)
                ),
                images: Vec::new(),
                details: Some(serde_json::json!({
                    "runId": run_id,
                    "delivery": delivery.as_str(),
                })),
                structured_content: None,
                is_error: false,
                blocked: false,
                terminate: false,
            }
        })
    }
}
