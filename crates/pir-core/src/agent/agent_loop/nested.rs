use super::*;

/// Build the sink nested executions use to surface `tool_execution_*` events:
/// forwarded to the run's event handler (with `parentToolCallId`), to the
/// native plugin fan-out, and to the extension runtime.
/// One streamed lifecycle event from the tool scheduler's progress sink.
pub(crate) struct ToolProgressItem {
    pub(crate) event: crate::agent::tool_batch::ToolExecutionEvent,
    /// The finalized result's wire shape for an `End`; `None` for a `Start`.
    pub(crate) result: Option<JsonValue>,
}
