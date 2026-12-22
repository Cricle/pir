use super::*;

/// The finalized assistant message a `message_end` repair may rewrite (the
/// `tool-repair` builtin's native seam, scope doc §2): the message is handed
/// over by value together with the runtime state the repair core needs — the
/// current model id (the model-gated strip-pass gates read it) and the run
/// registry's name→parameters schemas (the live-schema repair and the grammar
/// recovery's known-tool gate read them).
#[derive(Debug, Clone)]
pub struct MessageEndRepairContext {
    /// The assistant message as the stream finalized it, before it is
    /// assigned to the terminal, pushed into the context, persisted, or its
    /// tool calls extracted.
    pub message: AssistantMessage,
    /// Current runtime model; `None` for model-less embedders (the strip
    /// passes stay off, like the TS `safeGetModel` miss).
    pub model: Option<Model>,
    /// Active tool schemas, name → `AgentTool::parameters()` (the run
    /// registry; `parameters()` is `None`-free via `JsonValue::Null`, which
    /// the repair core treats as "no schema, skip"). Lazily materialized and
    /// shared across a run's messages: see [`ActiveToolSchemas`].
    pub active_tools: ActiveToolSchemas,
}
