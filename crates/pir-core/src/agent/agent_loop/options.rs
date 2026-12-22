use super::*;

/// Optional behavior for [`run_with_options`].
///
/// `Default` is implemented by hand: the documented contract for
/// [`Self::prepare_next_turn_needs_completed`] is `true` (upstream
/// `AgentTurnContext` ALWAYS carries the completed `message`/`toolResults`,
/// `packages/agent/src/types.ts:135-144`), and a derived `Default` would
/// silently hand every external hook an empty snapshot.
pub struct LoopOptions {
    pub events: Option<EventHandler>,
    /// Host event payload subset; defaults to [`AgentEventInterest::ALL`].
    /// Hosts that ignore the message lifecycle (the TUI) can avoid the owned
    /// message clones those events would otherwise require.
    pub event_interest: AgentEventInterest,
    pub steering: Option<FollowUpFn>,
    pub compaction: Option<CompactionFn>,
    /// `transform_context` (upstream `transformContext`): transforms the
    /// context handed to each provider request without mutating the run
    /// transcript. `None` hands the context through unchanged.
    pub transform_context: Option<TransformContextHook>,
    /// `prepare_next_turn` (upstream `prepareNextTurn`): replacement
    /// context/model/thinking state and messages to append after a completed
    /// turn, before the next turn starts. `None` keeps the current state.
    pub prepare_next_turn: Option<PrepareNextTurnHook>,
    /// Whether the `prepare_next_turn` hook reads its completed-turn snapshot.
    /// `false` skips the per-turn assistant/tool-result clone for hosts whose
    /// hook only reads live model/thinking cells (the session path). The hook
    /// is still invoked, but its `FinishTurnContext` carries an EMPTY snapshot
    /// (`AssistantMessage::default()` and no tool results). `true` is the
    /// conservative default for external hooks and is REQUIRED by any hook
    /// that reads `message`/`tool_results`/`turn_index`.
    pub prepare_next_turn_needs_completed: bool,
    /// When present, this is used instead of `LoopDeps::stream` and gives the
    /// caller full stream lifecycle events.
    pub event_stream: Option<EventStreamFn>,
    /// Per-message persistence sink: invoked with every message the run
    /// appends to the context (tool-loadout declarations, assistant messages,
    /// tool results) at its `message_end`, in append order. Hosts use it to
    /// persist during the run so a mid-run crash loses nothing.
    pub persist_message: Option<PersistMessageFn>,
    /// Messages the caller already appended to the starting context for THIS
    /// run (the starting prompt and any next-turn messages). The loop emits
    /// their host `message_start`/`message_end` pair and the extension
    /// `message_start`/`message_end` pair right after the first `turn_start`
    /// (upstream announces the initial messages after `agent_start` and
    /// `turn_start`), but does not re-add or re-persist them. A handler
    /// replacement rewrites the matching transcript entry. Empty for
    /// embedders that own their events.
    pub preamble_messages: Vec<Message>,
    /// Starting messages the loop itself appends and persists (the session
    /// prompt path): each entry drives the full message lifecycle and the
    /// handler replacement is applied BEFORE the message enters the context
    /// and storage. See [`PreambleMessage`].
    pub preamble: Vec<PreambleMessage>,
    /// Tool names a transcript prefix (carried outside `context.messages` by a
    /// streaming [`pir_ai_types::MessageSource`]) already declared.
    ///
    /// `declareToolChanges` seeds its state from the transcript's system
    /// declaration messages. A host that streams the history supplies those
    /// names here so the first request does not re-declare the loadout the
    /// session already sent. `None` keeps the resident-transcript behavior.
    pub initial_declared_tools: Option<std::collections::BTreeSet<String>>,
}
