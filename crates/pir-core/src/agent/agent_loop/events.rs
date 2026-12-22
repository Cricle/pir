use super::*;

/// Agent and turn lifecycle events.
#[derive(Debug, Clone)]
pub enum AgentEvent {
    AgentStart {
        /// SHARED run transcript (refcount bump, never a deep copy): every
        /// in-tree consumer ignores it, and a consumer that wants the data
        /// can retain it without forcing the loop to materialize an owned
        /// context.
        context: Arc<Context>,
    },
    AgentEnd {
        /// SHARED run result: the same allocation [`run_with_options_shared`]
        /// returns (a refcount bump, never a deep copy of terminal/tool
        /// results/new messages). Consumers that only read fields borrow it;
        /// an owner uses [`Arc::unwrap_or_clone`] when it needs the value.
        result: Arc<LoopResult>,
    },
    TurnStart {
        turn: usize,
        /// SHARED run transcript (refcount bump, never a deep copy).
        context: Arc<Context>,
    },
    TurnEnd {
        turn: usize,
        /// Shared with the finish-turn snapshot and the completion record:
        /// each turn cloned the assistant message/tool results once per
        /// consumer. `Arc` makes the extra owners refcount bumps.
        message: Arc<AssistantMessage>,
        /// This turn's tool-result messages in assistant source order
        /// (upstream `turn_end.toolResults`); empty for a turn that issued no
        /// tool calls. A synthetic terminal turn carries the results of the
        /// calls that ENDED the run (the degenerate-loop stop), not an empty
        /// slice — `finish_turn` observes the same set.
        tool_results: Arc<[ToolResultMessage]>,
    },
    /// A NON-assistant message entered the transcript (upstream
    /// `message_start` for user/tool-result/custom roles). Assistant messages
    /// use [`AgentEvent::StreamStart`] instead, which is also serialized as
    /// `message_start`.
    MessageStart {
        /// The turn the message is announced for; `0` for the run's starting
        /// prompt (upstream announces it before the first loop turn).
        turn: usize,
        message: Message,
    },
    /// The paired `message_end` for [`AgentEvent::MessageStart`].
    MessageEnd {
        turn: usize,
        message: Message,
    },
    StreamStart {
        turn: usize,
        /// The empty/partial assistant message the stream starts with
        /// (upstream emits `message_start` with the stream's first partial,
        /// agent-loop.ts:416-421; a stream with no start event emits it with
        /// the final message instead, agent-loop.ts:451-456).
        message: AssistantMessage,
    },
    StreamEvent {
        turn: usize,
        event: AssistantMessageEvent,
    },
    StreamEnd {
        turn: usize,
        message: AssistantMessage,
    },
    ToolExecutionStart {
        turn: usize,
        event: crate::agent::tool_batch::ToolExecutionEvent,
        /// The call's arguments (upstream `tool_execution_start.args`), so a
        /// JSON/SDK consumer can render the call from the start frame alone.
        args: serde_json::Value,
    },
    ToolExecutionEnd {
        turn: usize,
        event: crate::agent::tool_batch::ToolExecutionEvent,
        /// The finished result in upstream `AgentToolResult` wire shape
        /// (`content` block array, optional `details`/`structuredContent`).
        result: serde_json::Value,
    },
    /// A running tool reported a partial result (upstream
    /// `tool_execution_update`, agent-loop.ts:792). Carries the call identity
    /// so a host can route the update to the right tool block; root-level
    /// updates only (nested calls keep their own event sink).
    ToolExecutionUpdate {
        turn: usize,
        call_id: String,
        tool_name: String,
        /// Parent call id for nested (tool-issued) calls; `None` for
        /// model-issued calls.
        parent_call_id: Option<String>,
        /// The call's arguments (upstream `tool_execution_update.args`).
        args: serde_json::Value,
        /// The partial result in upstream `partialResult` shape.
        partial: serde_json::Value,
    },
    Compaction {
        turn: usize,
    },
}
