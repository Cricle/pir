//! Typed SDK events and the bridge from the internal loop/plugin dispatch.
//!
//! [`SdkEvent`] is the stable, typed projection of the internal
//! [`AgentEvent`](crate::agent::agent_loop::AgentEvent), plugin
//! `tool_execution_update` payloads, and the session-level
//! [`SessionEvent`]s (`queue_update`, `compaction_start/_end`,
//! `entry_appended`, `session_info_changed`, `thinking_level_changed`,
//! `bash_execution_update`, `auto_retry_start/_end`,
//! `summarization_retry_scheduled/_attempt_start/_finished`,
//! `background_tool_end`).
//! Fields are typed wherever the internal types are public
//! ([`AssistantMessage`], tool-call ids); raw [`serde_json::Value`] appears
//! only for tool arguments/partial results and entry snapshots, whose shape is
//! tool/transcript-defined.
//!
//! [`SdkEvent::from_session_event`] is the public projection for hosts that
//! subscribe to a session directly; [`crate::sdk::Agent`] uses the same
//! function to mirror session events onto an active prompt stream. Its
//! loop-event counterpart is [`from_loop_event`], which projects the FULL
//! [`AgentEvent`] stream: non-assistant message lifecycles
//! (`TranscriptMessageStart`/`TranscriptMessageEnd`), the assistant stream's
//! tool-call frames, the `done`/`error` terminal frames, and the per-run
//! `AgentEnd`.

use std::sync::{Arc, Mutex};

use serde_json::Value as JsonValue;

use crate::agent::agent_loop::AgentEvent;
use crate::agent_session::SessionEvent;
use crate::plugins::{
    AgentPlugin, EventInterest, PluginEvent, PluginEventOutcome, PluginFuture, PluginInfo,
};
use pir_ai_types::{
    AssistantMessage, AssistantMessageEvent, ErrorReason, Message, TerminalReason, ToolCall,
};

use super::outcome::AgentOutcome;

/// One lifecycle event of an agent run, streamed by
/// [`crate::sdk::Agent::prompt_stream`].
///
/// The sequence for a simple one-turn run is
/// `TurnStart → MessageStart → MessageUpdate*/MessageDone → MessageEnd →
/// TurnEnd → AgentEnd → AgentSettled`. The run's starting user message (and
/// any other non-assistant transcript message) is announced before the first
/// `TurnStart` by `TranscriptMessageStart`/`TranscriptMessageEnd`. A
/// tool-calling turn inserts
/// `ToolExecutionStart → ToolExecutionUpdate* → ToolExecutionEnd` between
/// `MessageEnd` and `TurnEnd`; the provider's incremental tool-call frames
/// arrive during the message stream as `ToolCallStart → ToolCallDelta* →
/// ToolCallEnd`, and a failed stream ends it with `MessageError` instead of
/// `MessageDone`. The next round-trip starts with a new `TurnStart`. A
/// threshold compaction surfaces as `Compaction` before the affected
/// `TurnStart`; a prompt that never starts yields `PromptRejected` followed
/// by `AgentSettled`.
///
/// `AgentEnd` is the end of one low-level agent-loop run (upstream
/// `agent_end`); the session may run the loop again after it. `AgentSettled`
/// is the SESSION settle (upstream `agent_settled`), emitted after the whole
/// prompt run — including any `agent_before_settle` continuation or
/// overflow-recovery run — not at the end of each low-level agent-loop run.
///
/// A stream produced by [`crate::sdk::Agent::prompt_stream_with_outcome`]
/// additionally carries [`SdkEvent::AgentOutcome`] immediately before the
/// final `AgentSettled`.
///
/// Delivery is best-effort for intermediate events under consumer lag: the
/// stream rides a bounded channel (configurable per agent), and pushes never
/// block the agent loop — when the channel is full the event is dropped. The
/// terminal events (`AgentSettled`, `AgentOutcome`, and the rejection pair)
/// are delivered with backpressure after the run settles. The stream ends
/// when the sender is closed.
#[derive(Debug, Clone)]
#[non_exhaustive]
pub enum SdkEvent {
    /// A new loop turn started (the model is about to be requested again,
    /// counting every agentic round-trip inside one prompt).
    TurnStart {
        /// One-based index of the turn inside the current prompt run.
        turn_index: usize,
    },

    /// A loop turn finished: the assistant message (and, when it requested
    /// tools, its tool results) completed. Emitted after
    /// [`SdkEvent::MessageEnd`].
    TurnEnd {
        /// One-based index of the turn inside the current prompt run.
        turn_index: usize,
        /// The assistant message that completed the turn.
        message: pir_ai_types::AssistantMessage,
        /// This turn's tool-result messages in assistant source order
        /// (upstream `turn_end.toolResults`); empty when the turn issued no
        /// tool calls (and for synthetic terminal turns).
        tool_results: Vec<pir_ai_types::ToolResultMessage>,
    },

    /// The assistant message stream started.
    MessageStart,

    /// A streaming content delta arrived.
    MessageUpdate {
        /// The incremental text.
        delta: String,
        /// `true` for reasoning/thinking deltas, `false` for answer text.
        thinking: bool,
    },

    /// The assistant message stream ended; the message is complete (it may
    /// still request tool calls).
    MessageEnd {
        /// The completed assistant message.
        message: pir_ai_types::AssistantMessage,
    },

    /// A NON-assistant transcript message entered the run (upstream
    /// `message_start` for system/user/developer/toolResult/custom messages;
    /// the loop announces these outside the assistant provider stream).
    ///
    /// The assistant message lifecycle is [`SdkEvent::MessageStart`] →
    /// [`SdkEvent::MessageUpdate`]/[`SdkEvent::MessageDone`] →
    /// [`SdkEvent::MessageEnd`]. `message` is the role-bearing message
    /// verbatim, so a host can render prompts, tool results, and custom
    /// messages from the lifecycle alone.
    TranscriptMessageStart {
        /// The loop turn the message is announced for; `0` marks the run's
        /// starting prompt/preamble.
        turn: usize,
        /// The announced message (its `role` selects user/system/developer/
        /// toolResult).
        message: Message,
    },

    /// The paired `message_end` for [`SdkEvent::TranscriptMessageStart`]
    /// (upstream `message_end` for non-assistant messages). After a
    /// `message_end` handler replacement this is the value that entered the
    /// transcript.
    TranscriptMessageEnd {
        /// The loop turn the message belongs to.
        turn: usize,
        /// The finalized message.
        message: Message,
    },

    /// A tool-call content block started streaming (upstream
    /// `message_update` with a `toolcall_start` assistant event).
    ToolCallStart {
        /// The loop turn the stream belongs to.
        turn: usize,
        /// Index of the tool-call block in the assistant message content.
        content_index: usize,
    },

    /// One tool-call argument fragment arrived (upstream `message_update`
    /// with a `toolcall_delta` assistant event). Concatenating the deltas in
    /// arrival order yields the provider's JSON arguments; the parsed final
    /// value is [`SdkEvent::ToolCallEnd`]'s `tool_call`.
    ToolCallDelta {
        /// The loop turn the stream belongs to.
        turn: usize,
        /// Index of the tool-call block.
        content_index: usize,
        /// The raw JSON argument fragment.
        delta: String,
    },

    /// A tool-call content block finished streaming (upstream
    /// `message_update` with a `toolcall_end` assistant event).
    ToolCallEnd {
        /// The loop turn the stream belongs to.
        turn: usize,
        /// Index of the tool-call block.
        content_index: usize,
        /// The complete parsed tool call (id, name, arguments).
        tool_call: ToolCall,
    },

    /// The assistant message completed successfully (upstream
    /// `message_update` with a `done` assistant event). Emitted before
    /// [`SdkEvent::MessageEnd`], which carries the loop-finalized message.
    MessageDone {
        /// The loop turn the stream belongs to.
        turn: usize,
        /// The terminal reason (`stop`/`length`/`toolUse`/`deferred`).
        reason: TerminalReason,
        /// The provider's completed message.
        message: AssistantMessage,
    },

    /// The assistant message stream ended in an error (upstream
    /// `message_update` with an `error` assistant event). Emitted before
    /// [`SdkEvent::MessageEnd`], which carries the same errored message after
    /// loop finalization.
    MessageError {
        /// The loop turn the stream belongs to.
        turn: usize,
        /// `error` or `aborted`.
        reason: ErrorReason,
        /// The provider's errored message.
        message: AssistantMessage,
    },

    /// A tool call started executing.
    ToolExecutionStart {
        /// Provider tool-call id.
        call_id: String,
        /// Tool name as requested by the model.
        tool_name: String,
        /// Parent call id for nested (tool-issued) calls.
        parent_call_id: Option<String>,
        /// The call's arguments in the same wire shape as the internal loop's
        /// `tool_execution_start.args` (the model's argument object; `null`
        /// when arguments were truncated or unavailable). Renders the call
        /// from the start frame alone.
        args: JsonValue,
    },

    /// A long-running tool reported a partial result (upstream tool
    /// `onUpdate`). The payload shape is tool-defined.
    ///
    /// Updates are enqueued on the same ordered run channel as loop events and
    /// are best-effort: an update is dropped when that bounded channel is
    /// full. Source-side update dispatch is fire-and-forget, so an update
    /// racing the turn end may be observed after [`SdkEvent::ToolExecutionEnd`];
    /// the end event's `result` is authoritative.
    ToolExecutionUpdate {
        /// Provider tool-call id.
        tool_call_id: String,
        /// Tool name, when the update carries it.
        tool_name: Option<String>,
        /// Parent call id for nested (tool-issued) calls.
        parent_call_id: Option<String>,
        /// The call's arguments in the same wire shape as
        /// [`SdkEvent::ToolExecutionStart::args`] (upstream
        /// `ToolExecutionUpdateEvent.args`); `null` when the source update
        /// carried none. Rendering a progress line needs the call identity, not
        /// a second copy of the start frame, but carrying it here keeps
        /// start/update/end self-describing.
        args: JsonValue,
        /// Partial result JSON (`{content, details, isError}`), tool-defined.
        partial: JsonValue,
    },

    /// A tool call finished executing.
    ToolExecutionEnd {
        /// Provider tool-call id.
        call_id: String,
        /// Tool name as requested by the model.
        tool_name: String,
        /// Whether the result is treated as an error.
        is_error: bool,
        /// Monotonic execution duration, when the tool ran.
        duration_ms: Option<u64>,
        /// Parent call id for nested (tool-issued) calls.
        parent_call_id: Option<String>,
        /// The finished result in upstream `AgentToolResult` wire shape
        /// (`content` block array, optional `details`/`structuredContent`/
        /// `terminate`), the same value as the internal loop's
        /// `tool_execution_end.result`.
        result: JsonValue,
    },

    /// The context was compacted (threshold-triggered inside a run).
    Compaction,

    /// The session's steering/follow-up queues changed (upstream
    /// `queue_update`, agent-session.ts:1047): the full pending texts of both
    /// queues after a push, drain, or clear. The internal host-only
    /// "delivered by this update" lists are not projected — an SDK consumer
    /// sees the queue state, exactly like the upstream event.
    QueueUpdate {
        /// Pending steering message texts (upstream `steering`).
        steering: Vec<String>,
        /// Pending follow-up message texts (upstream `followUp`).
        follow_up: Vec<String>,
    },

    /// A compaction run started (upstream `compaction_start`), with its
    /// trigger: `"manual"`, `"threshold"`, or `"overflow"`.
    CompactionStart {
        /// The trigger (upstream `reason`).
        reason: String,
    },

    /// A compaction run finished (upstream `compaction_end`). `result` is the
    /// upstream `CompactionResult` wire shape on success; `error_message` is
    /// set when the run failed instead.
    CompactionEnd {
        /// The trigger (upstream `reason`).
        reason: String,
        /// The compaction result in its upstream wire shape, when it
        /// succeeded.
        result: Option<JsonValue>,
        /// Whether the run was aborted.
        aborted: bool,
        /// Whether the caller is expected to retry (upstream `willRetry`).
        will_retry: bool,
        /// The failure detail, when the run failed.
        error_message: Option<String>,
    },

    /// One entry was appended to the session transcript (upstream
    /// `entry_appended`): a message entry (`{id, message}`) or a non-message
    /// entry in its wire shape. Use this to mirror the transcript without
    /// polling [`crate::sdk::Agent::transcript`].
    EntryAppended {
        /// The appended `SessionEntry` in its upstream wire shape.
        entry: JsonValue,
    },

    /// The session's display name changed (upstream `session_info_changed`);
    /// `name` is `None` when it was cleared.
    SessionInfoChanged {
        /// The session's current name.
        name: Option<String>,
    },

    /// The effective thinking level changed (upstream
    /// `thinking_level_changed`), in its wire form (`"low"`, `"high"`, ...).
    ThinkingLevelChanged {
        /// The new effective level.
        level: String,
    },

    /// A store-less (no session storage) agent's in-memory transcript was
    /// trimmed because it crossed the ephemeral history cap (PIR-BIN-075).
    ///
    /// pir bounds an embedded session without storage (upstream
    /// `SessionManager.inMemory` keeps the whole conversation); every drop is
    /// announced through this event, a `pir: warning: --no-session history
    /// trimmed: …` diagnostic, and [`crate::sdk::Agent::history_trimmed_messages`].
    /// A persisted session never emits it.
    HistoryTrimmed {
        /// How many of the OLDEST messages this trim dropped.
        dropped_messages: usize,
        /// Messages retained after the trim.
        retained_messages: usize,
        /// The message-count cap in force.
        max_messages: usize,
        /// The estimated-token cap in force.
        max_tokens: u64,
        /// Which cap forced the trim: `"messages"` or `"tokens"`.
        reason: &'static str,
        /// Cumulative messages dropped over the session's lifetime.
        total_dropped_messages: usize,
    },

    /// One streaming chunk of an out-of-loop bash execution (upstream
    /// `bash_execution_update`); `id` is the execution id when the caller
    /// supplied one.
    BashExecutionUpdate {
        /// The command id (upstream `id`).
        id: Option<String>,
        /// The incremental output chunk.
        delta: String,
    },

    /// A transport retry was scheduled (upstream `auto_retry_start`): the
    /// request will be retried after `delay_ms`.
    AutoRetryStart {
        /// 1-based ordinal of the retry about to run.
        attempt: u32,
        /// The configured retry budget.
        max_attempts: u32,
        /// The wait before the retry, in milliseconds.
        delay_ms: u64,
        /// The error that triggered the retry.
        error_message: String,
    },

    /// A retried request resolved (upstream `auto_retry_end`).
    AutoRetryEnd {
        /// Whether the retried request eventually succeeded.
        success: bool,
        /// The retry ordinal that succeeded (or the number scheduled).
        attempt: u32,
        /// The final error text; `None` on success.
        final_error: Option<String>,
    },

    /// A summarizer (compaction / branch-summary) retry was scheduled
    /// (upstream `summarization_retry_scheduled`), with the backoff that is
    /// about to be slept.
    SummarizationRetryScheduled {
        /// 1-based retry ordinal.
        attempt: u32,
        /// The summarizer retry budget.
        max_attempts: u32,
        /// The wait before the retry, in milliseconds.
        delay_ms: u64,
        /// The error that triggered the retry.
        error_message: String,
    },

    /// A summarizer retry backoff elapsed and the call is being re-issued
    /// (upstream `summarization_retry_attempt_start`). `source` is
    /// `"branchSummary"` or `"compaction"`; `reason` carries the compaction
    /// trigger (`"manual"`/`"threshold"`/`"overflow"`) for the latter.
    SummarizationRetryAttemptStart {
        /// Which summarizer owns the retry (upstream `source`).
        source: String,
        /// The compaction trigger when `source == "compaction"`.
        reason: Option<String>,
    },

    /// The summarizer retry loop closed (upstream
    /// `summarization_retry_finished`).
    SummarizationRetryFinished,

    /// A background tool call finished after the turn that requested it
    /// (pir extension, `TOOL-BACKGROUND-SCOPE.md` §2.4.3). The batch already
    /// answered with a placeholder; this carries the real result so a host
    /// can replace it in place.
    BackgroundToolEnd {
        /// Provider tool-call id of the detached call.
        call_id: String,
        /// Tool name.
        tool_name: String,
        /// The requesting call id for nested detached calls.
        parent_call_id: Option<String>,
        /// Whether the real result is an error.
        is_error: bool,
        /// Execution duration of the real call.
        duration_ms: Option<u64>,
        /// The real result's text output.
        output: String,
        /// The real result's image blocks.
        images: Vec<pir_ai_types::ImageContent>,
        /// The real result's `details` payload, verbatim.
        details: Option<JsonValue>,
        /// The real result's `structuredContent` payload, verbatim.
        structured_content: Option<JsonValue>,
        /// The completion's usage: the `afterToolCall` hook's report for the
        /// real result, superseded by a parseable `tool_result` handler report
        /// (same precedence as a foreground tool-result message).
        usage: Option<pir_ai_types::Usage>,
    },

    /// The prompt was rejected before starting (most often because another
    /// run is already streaming on this agent). The rejection detail is
    /// human-readable; no run events follow and the stream ends right after
    /// the trailing [`SdkEvent::AgentSettled`].
    PromptRejected {
        /// Why the prompt did not start.
        message: String,
    },

    /// One low-level agent-loop run ended (upstream `agent_end`). `messages`
    /// is EVERY message that run appended, in append order (the upstream
    /// `agent_end.messages` slice: assistant messages, tool results, and
    /// injected prompts — not the full transcript).
    ///
    /// The session may run the loop again after this event
    /// (`agent_before_settle` continuation, overflow recovery), so this is
    /// not terminal: [`SdkEvent::AgentSettled`] still ends the prompt run.
    AgentEnd {
        /// Messages the run appended, in append order.
        messages: Vec<Message>,
        /// Upstream session `agent_end.willRetry`: whether the session will
        /// re-run the loop after this event (the loop's own retry verdict at
        /// the run boundary).
        will_retry: bool,
    },

    /// The complete terminal outcome of the run (terminal message, tool
    /// results, usage, turns, aborted flag).
    ///
    /// Only [`crate::sdk::Agent::prompt_stream_with_outcome`] emits this
    /// event; it arrives immediately before the final
    /// [`SdkEvent::AgentSettled`]. Plain
    /// [`Agent::prompt_stream`](crate::sdk::Agent::prompt_stream) skips
    /// outcome capture (and its clone of the terminal message and tool
    /// results) entirely.
    AgentOutcome(Box<AgentOutcome>),

    /// The prompt run settled; no more events follow on this stream.
    AgentSettled {
        /// Whether the run stopped because it was aborted.
        aborted: bool,
    },
}

impl SdkEvent {
    /// A stable, snake_case name for this event — the wire name the upstream
    /// event payloads use (`turn_start`, `message_update`, `tool_execution_end`,
    /// `agent_settled`, …).
    ///
    /// Useful for logging, metrics, and the common "handle a few kinds, ignore
    /// the rest" consumer that does not want a 34-arm `match`:
    ///
    /// ```
    /// use pir_core::sdk::SdkEvent;
    ///
    /// fn describe(event: &SdkEvent) -> String {
    ///     match event.kind() {
    ///         "message_update" => format!("delta: {}", event.text_delta().unwrap_or_default()),
    ///         other => other.to_owned(),
    ///     }
    /// }
    /// ```
    pub fn kind(&self) -> &'static str {
        match self {
            SdkEvent::TurnStart { .. } => "turn_start",
            SdkEvent::TurnEnd { .. } => "turn_end",
            SdkEvent::MessageStart => "message_start",
            SdkEvent::MessageUpdate { .. } => "message_update",
            SdkEvent::MessageEnd { .. } => "message_end",
            SdkEvent::TranscriptMessageStart { .. } => "transcript_message_start",
            SdkEvent::TranscriptMessageEnd { .. } => "transcript_message_end",
            SdkEvent::ToolCallStart { .. } => "tool_call_start",
            SdkEvent::ToolCallDelta { .. } => "tool_call_delta",
            SdkEvent::ToolCallEnd { .. } => "tool_call_end",
            SdkEvent::MessageDone { .. } => "message_done",
            SdkEvent::MessageError { .. } => "message_error",
            SdkEvent::ToolExecutionStart { .. } => "tool_execution_start",
            SdkEvent::ToolExecutionUpdate { .. } => "tool_execution_update",
            SdkEvent::ToolExecutionEnd { .. } => "tool_execution_end",
            SdkEvent::Compaction => "compaction",
            SdkEvent::QueueUpdate { .. } => "queue_update",
            SdkEvent::CompactionStart { .. } => "compaction_start",
            SdkEvent::CompactionEnd { .. } => "compaction_end",
            SdkEvent::EntryAppended { .. } => "entry_appended",
            SdkEvent::SessionInfoChanged { .. } => "session_info_changed",
            SdkEvent::ThinkingLevelChanged { .. } => "thinking_level_changed",
            SdkEvent::HistoryTrimmed { .. } => "history_trimmed",
            SdkEvent::BashExecutionUpdate { .. } => "bash_execution_update",
            SdkEvent::AutoRetryStart { .. } => "auto_retry_start",
            SdkEvent::AutoRetryEnd { .. } => "auto_retry_end",
            SdkEvent::SummarizationRetryScheduled { .. } => "summarization_retry_scheduled",
            SdkEvent::SummarizationRetryAttemptStart { .. } => "summarization_retry_attempt_start",
            SdkEvent::SummarizationRetryFinished => "summarization_retry_finished",
            SdkEvent::BackgroundToolEnd { .. } => "background_tool_end",
            SdkEvent::PromptRejected { .. } => "prompt_rejected",
            SdkEvent::AgentEnd { .. } => "agent_end",
            SdkEvent::AgentOutcome(_) => "agent_outcome",
            SdkEvent::AgentSettled { .. } => "agent_settled",
        }
    }

    /// The text of a streaming delta ([`SdkEvent::MessageUpdate`]), or `None`
    /// for every other event.
    ///
    /// Assistant text and thinking both arrive as `MessageUpdate`; use
    /// [`SdkEvent::is_thinking`] to tell them apart.
    pub fn text_delta(&self) -> Option<&str> {
        match self {
            SdkEvent::MessageUpdate { delta, .. } => Some(delta),
            _ => None,
        }
    }

    /// Whether this event is a THINKING delta (a `MessageUpdate` produced by
    /// the model's reasoning channel) rather than assistant text.
    pub fn is_thinking(&self) -> bool {
        matches!(self, SdkEvent::MessageUpdate { thinking: true, .. })
    }

    /// Whether this event ends the stream: [`SdkEvent::AgentSettled`] is the
    /// documented terminal event, and [`SdkEvent::PromptRejected`] is followed
    /// by it.
    pub fn is_terminal(&self) -> bool {
        matches!(self, SdkEvent::AgentSettled { .. })
    }

    /// Project one session-level [`SessionEvent`] into its SDK event.
    ///
    /// [`crate::sdk::Agent`] subscribes to the session event stream and pushes
    /// these onto the active prompt stream, so an embedder that only consumes
    /// [`SdkEvent`] also observes the out-of-loop events (queue changes,
    /// compaction lifecycle, transcript appends, retries, bash output).
    ///
    /// `SessionEvent::AgentSettled` maps to `None`: the SDK stream's terminal
    /// [`SdkEvent::AgentSettled`] is emitted once by the run driver after the
    /// whole prompt settles, and projecting the session event too would
    /// duplicate it. Exposed publicly because a host that subscribes with
    /// [`crate::agent_session::AgentSession::on_session_event`] directly can
    /// reuse the exact same projection.
    pub fn from_session_event(event: &SessionEvent) -> Option<Self> {
        match event {
            SessionEvent::QueueUpdate {
                steering,
                follow_up,
                ..
            } => Some(Self::QueueUpdate {
                steering: steering.clone(),
                follow_up: follow_up.clone(),
            }),

            SessionEvent::CompactionStart { reason } => Some(Self::CompactionStart {
                reason: (*reason).to_owned(),
            }),
            SessionEvent::CompactionEnd {
                reason,
                result,
                aborted,
                will_retry,
                error_message,
            } => Some(Self::CompactionEnd {
                reason: (*reason).to_owned(),
                result: result.clone(),
                aborted: *aborted,
                will_retry: *will_retry,
                error_message: error_message.clone(),
            }),
            SessionEvent::AgentSettled { .. } => None,
            SessionEvent::EntryAppended { entry } => Some(Self::EntryAppended {
                entry: entry.clone(),
            }),
            SessionEvent::SessionInfoChanged { name } => {
                Some(Self::SessionInfoChanged { name: name.clone() })
            }
            SessionEvent::ThinkingLevelChanged { level } => Some(Self::ThinkingLevelChanged {
                level: level.clone(),
            }),
            // Non-exhaustive session enum addition (PIR-BIN-075): the arms
            // below all pre-date it, so anything else stays unprojected. This
            // one is projected because an embedded app has no stderr reader
            // and no `get_state`: its ONLY drop signal is here.
            SessionEvent::HistoryTrimmed {
                dropped_messages,
                retained_messages,
                max_messages,
                max_tokens,
                reason,
                total_dropped_messages,
            } => Some(Self::HistoryTrimmed {
                dropped_messages: *dropped_messages,
                retained_messages: *retained_messages,
                max_messages: *max_messages,
                max_tokens: *max_tokens,
                reason,
                total_dropped_messages: *total_dropped_messages,
            }),
            SessionEvent::BashExecutionUpdate { id, delta } => Some(Self::BashExecutionUpdate {
                id: id.clone(),
                delta: delta.clone(),
            }),
            SessionEvent::AutoRetryStart {
                attempt,
                max_attempts,
                delay_ms,
                error_message,
            } => Some(Self::AutoRetryStart {
                attempt: *attempt,
                max_attempts: *max_attempts,
                delay_ms: *delay_ms,
                error_message: error_message.clone(),
            }),
            SessionEvent::AutoRetryEnd {
                success,
                attempt,
                final_error,
            } => Some(Self::AutoRetryEnd {
                success: *success,
                attempt: *attempt,
                final_error: final_error.clone(),
            }),
            SessionEvent::SummarizationRetryScheduled {
                attempt,
                max_attempts,
                delay_ms,
                error_message,
            } => Some(Self::SummarizationRetryScheduled {
                attempt: *attempt,
                max_attempts: *max_attempts,
                delay_ms: *delay_ms,
                error_message: error_message.clone(),
            }),
            SessionEvent::SummarizationRetryAttemptStart { source } => {
                // Project the typed source directly. The previous shape
                // serialized the WHOLE event to a `serde_json::Value` just to
                // read these two fields back out.
                let (source, reason) = match source {
                    crate::agent_session::SummarizationRetrySource::BranchSummary => {
                        ("branchSummary", None)
                    }
                    crate::agent_session::SummarizationRetrySource::Compaction { reason } => {
                        ("compaction", Some((*reason).to_owned()))
                    }
                };
                Some(Self::SummarizationRetryAttemptStart {
                    source: source.to_owned(),
                    reason,
                })
            }
            SessionEvent::SummarizationRetryFinished => Some(Self::SummarizationRetryFinished),
            SessionEvent::BackgroundToolEnd {
                call_id,
                tool_name,
                parent_call_id,
                is_error,
                duration_ms,
                output,
                images,
                details,
                structured_content,
                usage,
            } => Some(Self::BackgroundToolEnd {
                call_id: call_id.clone(),
                tool_name: tool_name.clone(),
                parent_call_id: parent_call_id.clone(),
                is_error: *is_error,
                duration_ms: *duration_ms,
                output: output.clone(),
                images: images.clone(),
                details: details.clone(),
                structured_content: structured_content.clone(),
                usage: *usage,
            }),
        }
    }

    /// [`SdkEvent::from_session_event`] for a session event the caller OWNS
    /// and will not use again.
    ///
    /// The session-event fan-out hands every subscriber an owned event (the
    /// last one the original, earlier ones their own clone), so the live
    /// prompt-stream bridge never needs the event afterwards. Projecting
    /// through the borrowed entry point deep-cloned every payload
    /// (`EntryAppended`'s whole JSON entry included) and then dropped the
    /// event; this variant moves those fields into the SDK event instead.
    /// The public borrowed projection stays unchanged for hosts that still
    /// hold the event.
    pub(crate) fn from_session_event_owned(event: SessionEvent) -> Option<Self> {
        match event {
            SessionEvent::QueueUpdate {
                steering,
                follow_up,
                ..
            } => Some(Self::QueueUpdate {
                steering,
                follow_up,
            }),
            SessionEvent::CompactionStart { reason } => Some(Self::CompactionStart {
                reason: reason.to_owned(),
            }),
            SessionEvent::CompactionEnd {
                reason,
                result,
                aborted,
                will_retry,
                error_message,
            } => Some(Self::CompactionEnd {
                reason: reason.to_owned(),
                result,
                aborted,
                will_retry,
                error_message,
            }),
            SessionEvent::AgentSettled { .. } => None,
            SessionEvent::EntryAppended { entry } => Some(Self::EntryAppended { entry }),
            SessionEvent::SessionInfoChanged { name } => Some(Self::SessionInfoChanged { name }),
            SessionEvent::ThinkingLevelChanged { level } => {
                Some(Self::ThinkingLevelChanged { level })
            }
            // PIR-BIN-075: an embedded consumer has no stderr reader and no
            // `get_state`, so this event is its only signal that the store-less
            // transcript was trimmed.
            SessionEvent::HistoryTrimmed {
                dropped_messages,
                retained_messages,
                max_messages,
                max_tokens,
                reason,
                total_dropped_messages,
            } => Some(Self::HistoryTrimmed {
                dropped_messages,
                retained_messages,
                max_messages,
                max_tokens,
                reason,
                total_dropped_messages,
            }),
            SessionEvent::BashExecutionUpdate { id, delta } => {
                Some(Self::BashExecutionUpdate { id, delta })
            }
            SessionEvent::AutoRetryStart {
                attempt,
                max_attempts,
                delay_ms,
                error_message,
            } => Some(Self::AutoRetryStart {
                attempt,
                max_attempts,
                delay_ms,
                error_message,
            }),
            SessionEvent::AutoRetryEnd {
                success,
                attempt,
                final_error,
            } => Some(Self::AutoRetryEnd {
                success,
                attempt,
                final_error,
            }),
            SessionEvent::SummarizationRetryScheduled {
                attempt,
                max_attempts,
                delay_ms,
                error_message,
            } => Some(Self::SummarizationRetryScheduled {
                attempt,
                max_attempts,
                delay_ms,
                error_message,
            }),
            SessionEvent::SummarizationRetryAttemptStart { source } => {
                let (source, reason) = match source {
                    crate::agent_session::SummarizationRetrySource::BranchSummary => {
                        ("branchSummary", None)
                    }
                    crate::agent_session::SummarizationRetrySource::Compaction { reason } => {
                        ("compaction", Some(reason.to_owned()))
                    }
                };
                Some(Self::SummarizationRetryAttemptStart {
                    source: source.to_owned(),
                    reason,
                })
            }
            SessionEvent::SummarizationRetryFinished => Some(Self::SummarizationRetryFinished),
            SessionEvent::BackgroundToolEnd {
                call_id,
                tool_name,
                parent_call_id,
                is_error,
                duration_ms,
                output,
                images,
                details,
                structured_content,
                usage,
            } => Some(Self::BackgroundToolEnd {
                call_id,
                tool_name,
                parent_call_id,
                is_error,
                duration_ms,
                output,
                images,
                details,
                structured_content,
                usage,
            }),
        }
    }
}

/// Project one internal loop event into its SDK event, or `None` when the
/// loop event has no SDK-facing projection (`AgentStart` bookkeeping and the
/// assistant stream's content-block start/end markers).
///
/// `AgentEnd` is projected to [`SdkEvent::AgentEnd`], NOT to
/// [`SdkEvent::AgentSettled`]: it marks the end of one low-level agent-loop
/// run, but the session may still issue further provider requests
/// (`agent_before_settle` continuation, overflow recovery) before the prompt
/// run settles. The SDK emits the terminal `AgentSettled` only after
/// [`crate::agent_session::AgentSession::prompt`] returns (upstream
/// `agent_settled`, not `agent_end`).
///
/// `capture_outcome` gates the [`AgentOutcome`] capture on `AgentEnd`: the
/// plain streaming path passes `false`, so the terminal message and the run's
/// tool-result messages are never cloned for an outcome nobody reads. Only
/// [`crate::sdk::Agent::prompt`] and
/// [`crate::sdk::Agent::prompt_stream_with_outcome`] capture.
///
/// `project_agent_end` gates the [`SdkEvent::AgentEnd`] payload: it is `true`
/// only when a live prompt stream can deliver the event, so a non-streaming
/// [`crate::sdk::Agent::prompt`] never clones the run's message slice twice
/// (once for the outcome, once for an event with no sink).
pub(crate) fn from_loop_event(
    event: AgentEvent,
    capture_outcome: bool,
    project_agent_end: bool,
) -> (Option<SdkEvent>, Option<AgentOutcome>) {
    match event {
        AgentEvent::AgentStart { .. } => (None, None),
        AgentEvent::StreamEvent { turn, event } => (stream_delta_event(turn, event), None),
        AgentEvent::TurnStart { turn, .. } => {
            (Some(SdkEvent::TurnStart { turn_index: turn }), None)
        }
        AgentEvent::StreamStart { .. } => (Some(SdkEvent::MessageStart), None),
        AgentEvent::StreamEnd { message, .. } => (Some(SdkEvent::MessageEnd { message }), None),
        // `AgentEvent::MessageStart`/`MessageEnd` announce NON-assistant
        // transcript messages (user/tool-result/custom). The assistant stream
        // lifecycle is `StreamStart`/`StreamEnd` (projected as
        // `MessageStart`/`MessageEnd`); these are projected as the separate
        // `TranscriptMessage*` pair so both lifecycles stay distinct.
        AgentEvent::MessageStart { turn, message } => (
            Some(SdkEvent::TranscriptMessageStart { turn, message }),
            None,
        ),
        AgentEvent::MessageEnd { turn, message } => {
            (Some(SdkEvent::TranscriptMessageEnd { turn, message }), None)
        }
        AgentEvent::TurnEnd {
            turn,
            message,
            tool_results,
        } => (
            Some(SdkEvent::TurnEnd {
                turn_index: turn,
                message: (*message).clone(),
                tool_results: tool_results.to_vec(),
            }),
            None,
        ),
        AgentEvent::ToolExecutionStart { event, args, .. } => match event {
            crate::agent::tool_batch::ToolExecutionEvent::Start {
                call_id,
                tool_name,
                parent_call_id,
                ..
            } => (
                Some(SdkEvent::ToolExecutionStart {
                    call_id,
                    tool_name,
                    parent_call_id,
                    args,
                }),
                None,
            ),
            crate::agent::tool_batch::ToolExecutionEvent::End { .. } => (None, None),
        },
        AgentEvent::ToolExecutionEnd { event, result, .. } => match event {
            crate::agent::tool_batch::ToolExecutionEvent::End {
                call_id,
                tool_name,
                is_error,
                duration_ms,
                parent_call_id,
                ..
            } => (
                Some(SdkEvent::ToolExecutionEnd {
                    call_id,
                    tool_name,
                    is_error,
                    duration_ms,
                    parent_call_id,
                    result,
                }),
                None,
            ),
            crate::agent::tool_batch::ToolExecutionEvent::Start { .. } => (None, None),
        },
        AgentEvent::ToolExecutionUpdate {
            call_id,
            tool_name,
            parent_call_id,
            args,
            partial,
            ..
        } => (
            Some(SdkEvent::ToolExecutionUpdate {
                tool_call_id: call_id,
                tool_name: Some(tool_name),
                parent_call_id,
                args,
                partial,
            }),
            None,
        ),
        AgentEvent::Compaction { .. } => (Some(SdkEvent::Compaction), None),
        AgentEvent::AgentEnd { result } => {
            // `result` is shared with the run (and possibly the caller), so a
            // field move is not available. Clone ONLY the owned fields the SDK
            // outcome reports — and only when the caller asked for an outcome:
            // the plain streaming path reads `aborted` and skips the clones
            // entirely. `Arc::unwrap_or_clone` would also duplicate the whole
            // context, which the SDK outcome does not keep.
            let outcome = capture_outcome.then(|| loop_outcome(&result));
            // Terminal settlement is the caller's job: the session may re-enter
            // the loop (`agent_before_settle` continuation) after this event.
            let event = project_agent_end.then(|| {
                // Upstream `agent_end.messages` is `newMessages`: the run's
                // starting messages (after the leading tool-declaration system
                // message, agent-loop.ts:119-122/342-372) followed by what the
                // loop produced (agent-loop.ts:329). PIR-BIN-047 keeps
                // `LoopResult::new_messages` produced-only, so merge
                // `start_messages` in the same order the extension payload
                // uses.
                let leading_system = result
                    .new_messages
                    .iter()
                    .take_while(|message| matches!(message, Message::System(_)))
                    .count();
                let mut messages =
                    Vec::with_capacity(result.new_messages.len() + result.start_messages.len());
                messages.extend_from_slice(&result.new_messages[..leading_system]);
                messages.extend_from_slice(&result.start_messages);
                messages.extend_from_slice(&result.new_messages[leading_system..]);
                SdkEvent::AgentEnd {
                    messages,
                    // Same verdict the upstream session event carries: the loop
                    // already decided whether a retryable terminal is worth
                    // re-issuing at the session boundary.
                    will_retry: result.will_retry,
                }
            });
            (event, outcome)
        }
    }
}

/// Project a provider stream delta into its SDK event.
///
/// Text/thinking deltas keep their flat [`SdkEvent::MessageUpdate`] shape;
/// the tool-call frames get their own typed variants; `done`/`error` become
/// [`SdkEvent::MessageDone`]/[`SdkEvent::MessageError`]. The stream `start`
/// frame is already the assistant [`SdkEvent::MessageStart`] (the loop emits
/// `StreamStart` with the same partial), and the text/thinking block
/// start/end markers are not projected: the deltas plus the final message
/// carry everything a host renders.
fn stream_delta_event(turn: usize, event: AssistantMessageEvent) -> Option<SdkEvent> {
    match event {
        AssistantMessageEvent::TextDelta { delta, .. } => Some(SdkEvent::MessageUpdate {
            delta,
            thinking: false,
        }),
        AssistantMessageEvent::ThinkingDelta { delta, .. } => Some(SdkEvent::MessageUpdate {
            delta,
            thinking: true,
        }),
        AssistantMessageEvent::ToolCallStart { content_index, .. } => {
            Some(SdkEvent::ToolCallStart {
                turn,
                content_index,
            })
        }
        AssistantMessageEvent::ToolCallDelta {
            content_index,
            delta,
            ..
        } => Some(SdkEvent::ToolCallDelta {
            turn,
            content_index,
            delta,
        }),
        AssistantMessageEvent::ToolCallEnd {
            content_index,
            tool_call,
            ..
        } => Some(SdkEvent::ToolCallEnd {
            turn,
            content_index,
            tool_call,
        }),
        AssistantMessageEvent::Done { reason, message } => Some(SdkEvent::MessageDone {
            turn,
            reason,
            message,
        }),
        AssistantMessageEvent::Error { reason, error } => Some(SdkEvent::MessageError {
            turn,
            reason,
            message: error,
        }),
        AssistantMessageEvent::Start { .. }
        | AssistantMessageEvent::TextStart { .. }
        | AssistantMessageEvent::TextEnd { .. }
        | AssistantMessageEvent::ThinkingStart { .. }
        | AssistantMessageEvent::ThinkingEnd { .. } => None,
    }
}

/// Capture the SDK outcome from one finished loop run.
///
/// The agent-loop result is `Arc`-shared with the run, so the owned fields
/// the SDK outcome keeps are cloned here. Shared by the full event projection
/// and the non-streaming fast path, which needs the outcome but no
/// [`SdkEvent`]. This is the ONLY conversion: [`AgentOutcome`] is the SDK's
/// single terminal-state type (no intermediate per-run struct).
pub(crate) fn loop_outcome(result: &crate::agent::agent_loop::LoopResult) -> AgentOutcome {
    AgentOutcome::from_loop_result(result)
}

/// Fingerprints of `ToolExecutionUpdate` events the authoritative loop
/// projection already delivered during one streaming run.
///
/// The bridge plugin uses this to skip the SAME update when the plugin-host
/// fan-out (fired alongside the loop seam for every loop/nested tool update)
/// reaches it a second time; updates with no loop counterpart (plugin-service
/// calls, bare tool-service execution) are not recorded and still flow
/// through.
///
/// Entries expire after [`ToolUpdateDedupe::RETENTION`]. The bridge copy is
/// dispatched by a fire-and-forget task bounded by the session's
/// `EXT_DISPATCH_TIMEOUT` (10s); once that window has passed the bridge can
/// no longer deliver the update, so the fingerprint is dead weight. Without
/// expiry a long streaming run (a shell command emits a snapshot every
/// ~100ms, each fingerprint containing the rolling output window) kept every
/// fingerprint until stream detach — unbounded in run length. Expiry keeps
/// the set proportional to updates within the dispatch window while
/// preserving the exact-once guarantee.
///
/// `#[doc(hidden)] pub`: asserted directly by `tests/suites/sdk_event_units.rs`
/// (the live-key accounting and the retention prune).
#[doc(hidden)]
pub struct ToolUpdateDedupe {
    // R51/PROTOCOL v5: retain only a 128-bit digest per live update. The
    // previous shape kept the whole fingerprint String (call id + the tool's
    // rolling partial, tens of KiB per streaming snapshot) for 15 s.
    #[doc(hidden)]
    pub seen: std::collections::HashMap<u128, std::time::Instant>,
    inserts_since_prune: usize,
    retention: std::time::Duration,
}

impl Default for ToolUpdateDedupe {
    fn default() -> Self {
        Self {
            seen: std::collections::HashMap::new(),
            inserts_since_prune: 0,
            retention: Self::RETENTION,
        }
    }
}

impl ToolUpdateDedupe {
    /// Must stay strictly above the session's `EXT_DISPATCH_TIMEOUT` (10s,
    /// `crates/pir-core/src/agent_session/tools.rs`): the bridge plugin only observes an
    /// update from inside that bounded dispatch task.
    const RETENTION: std::time::Duration = std::time::Duration::from_secs(15);
    /// Prune amortization: a full retain pass every N inserts. Between passes
    /// expired entries are harmless (they can only cause a false skip if the
    /// exact same fingerprint is re-delivered, which requires a live bridge
    /// copy — impossible past `RETENTION`).
    #[doc(hidden)]
    pub const PRUNE_EVERY: usize = 64;

    /// Record one delivered update fingerprint (test seam: `pub` for
    /// `tests/suites/sdk_event_units.rs`; the production callers live inside
    /// this module).
    #[doc(hidden)]
    pub fn record(&mut self, fingerprint: String) {
        self.record_digest(fingerprint_key(&fingerprint));
    }

    /// Record one already-digested update identity (the production path:
    /// [`tool_update_digest`] hashes the same bytes without building the
    /// `String` the test seam above uses).
    pub(super) fn record_digest(&mut self, digest: u128) {
        let now = std::time::Instant::now();
        self.inserts_since_prune += 1;
        if self.inserts_since_prune >= Self::PRUNE_EVERY {
            self.prune(now);
        }
        self.seen.insert(digest, now);
    }

    /// Whether `fingerprint` was already delivered in this run.
    #[doc(hidden)]
    pub fn contains(&self, fingerprint: &str) -> bool {
        self.seen.contains_key(&fingerprint_key(fingerprint))
    }

    /// [`Self::contains`] for an already-digested identity.
    pub(super) fn contains_digest(&self, digest: u128) -> bool {
        self.seen.contains_key(&digest)
    }

    /// Drop every recorded fingerprint (stream detach).
    #[doc(hidden)]
    pub fn clear(&mut self) {
        self.seen.clear();
        self.inserts_since_prune = 0;
    }

    fn prune(&mut self, now: std::time::Instant) {
        self.seen
            .retain(|_, recorded| now.duration_since(*recorded) < self.retention);
        self.inserts_since_prune = 0;
    }

    /// Test-only 20ms stand-in for the 15s production retention.
    #[doc(hidden)]
    pub fn with_retention(retention: std::time::Duration) -> Self {
        Self {
            retention,
            ..Self::default()
        }
    }
}

/// 128-bit digest of one dedupe fingerprint. Two independently seeded
/// `DefaultHasher` passes keep the collision probability negligible while
/// retaining only 16 bytes per live update instead of the full call-id +
/// rolling-partial String (PROTOCOL v5). The value is ephemeral: it is only
/// compared against other fingerprints of the same short dispatch window.
fn fingerprint_key(fingerprint: &str) -> u128 {
    use std::hash::{Hash, Hasher};
    let mut lower = std::collections::hash_map::DefaultHasher::new();
    let mut upper = std::collections::hash_map::DefaultHasher::new();
    upper.write_u8(0xa5);
    fingerprint.hash(&mut lower);
    fingerprint.hash(&mut upper);
    ((upper.finish() as u128) << 64) | lower.finish() as u128
}

/// One streaming run's live sink state.
///
/// `#[doc(hidden)] pub`: constructed directly by
/// `tests/suites/sdk_event_units.rs`.
#[derive(Default)]
#[doc(hidden)]
pub struct SinkState {
    /// The run's event sender; `None` when no streaming run is attached.
    #[doc(hidden)]
    pub sender: Option<tokio::sync::mpsc::Sender<SdkEvent>>,
    /// Loop-delivered `ToolExecutionUpdate` fingerprints for this run (see
    /// [`ToolUpdateDedupe`]); cleared when a stream attaches/detaches.
    #[doc(hidden)]
    pub loop_tool_updates: ToolUpdateDedupe,
}

/// The live SDK event sink shared between the per-run event handler, the
/// bridge plugin, and the stream consumer. Empty when no streaming run is in
/// flight (plain [`crate::sdk::Agent::prompt`] leaves it empty).
///
/// The channel is the ONE bounded async channel of the run (no intermediate
/// sync stage and no forwarder thread), so loop events and bridge
/// `tool_execution_update` payloads share a single ordered queue.
#[doc(hidden)]
pub type SharedSink = Arc<Mutex<SinkState>>;

/// Push an event to the live sink, if a streaming run is attached.
///
/// The event is built on demand by `project`, which runs only when a sender
/// is attached and always UNDER the sink lock: a session event projected
/// outside the lock could otherwise enqueue after the stream's terminal
/// `AgentSettled` (P2-M). With the lock held on both sides, every push either
/// completes before the detach or observes `None` after it — no event can
/// follow the stream's terminal pair.
///
/// Non-blocking by contract: [`tokio::sync::mpsc::Sender::try_send`] never
/// awaits, so holding the sink mutex across the push cannot block the agent
/// loop or deadlock a `current_thread` runtime.
///
/// Drop policy: the run channel is bounded (default
/// [`super::agent::EVENT_CHANNEL_CAPACITY`], configurable through
/// [`crate::sdk::Agent::set_event_channel_capacity`]). When a slow consumer
/// has filled it, the NEWEST event — this one — is dropped and the run
/// continues; a detached/closed stream is ignored for the same reason.
/// Streaming is consequently best-effort under sustained lag; authoritative
/// terminal state is available from [`crate::sdk::Agent::prompt`]'s
/// [`AgentOutcome`] or, on a stream, from
/// [`crate::sdk::Agent::prompt_stream_with_outcome`]'s
/// [`SdkEvent::AgentOutcome`] (itself best-effort like every streamed event).
///
/// Session-level events fire on every transcript append; for a non-streaming
/// run ([`crate::sdk::Agent::prompt`]) there is no sink, so eagerly projecting
/// them deep-cloned the entry JSON (and every other payload) for a receiver
/// that does not exist. Handing the projection in as a closure makes that
/// impossible: no sender, no clone.
pub(crate) fn push_to_sink_lazy<F>(sink: &SharedSink, project: F)
where
    F: FnOnce() -> Option<SdkEvent>,
{
    let guard = sink
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    if let Some(sender) = guard.sender.as_ref() {
        if let Some(event) = project() {
            let _ = sender.try_send(event);
        }
    }
}

/// Canonical identity of one `ToolExecutionUpdate`: the call id plus the
/// tool-defined partial with the scheduler's identity stamps removed, so the
/// loop projection and the plugin-host bridge payload of the same update
/// compare equal. `SdkEvent::ToolExecutionUpdate.partial` is documented as
/// the tool-defined partial (`{content, details, isError}`), never the
/// scheduler's `toolCallId`/`toolName`/`args` stamps.
///
/// `#[doc(hidden)] pub`: asserted directly by
/// `tests/suites/sdk_event_units.rs`.
#[doc(hidden)]
pub fn tool_update_fingerprint(event: &SdkEvent) -> Option<String> {
    let SdkEvent::ToolExecutionUpdate {
        tool_call_id,
        partial,
        ..
    } = event
    else {
        return None;
    };
    let partial = stripped_partial(partial);
    Some(format!("{tool_call_id}\u{1f}{partial}"))
}

/// The tool-defined partial with the scheduler's identity stamps removed.
/// Borrowed unless a stamp was actually present (only plugin-host bridge
/// payloads carry them).
fn stripped_partial(partial: &serde_json::Value) -> std::borrow::Cow<'_, serde_json::Value> {
    let needs_strip = partial.as_object().is_some_and(|object| {
        ["toolCallId", "toolName", "parentToolCallId", "args"]
            .iter()
            .any(|key| object.contains_key(*key))
    });
    if !needs_strip {
        return std::borrow::Cow::Borrowed(partial);
    }
    // Only the plugin-host bridge payload carries scheduler identity stamps;
    // clone in that rare case instead of cloning every loop update's
    // (potentially large) partial just to remove absent keys.
    let mut value = partial.clone();
    if let Some(object) = value.as_object_mut() {
        object.remove("toolCallId");
        object.remove("toolName");
        object.remove("parentToolCallId");
        object.remove("args");
    }
    std::borrow::Cow::Owned(value)
}

/// Allocation-free digest of [`tool_update_fingerprint`].
///
/// The String fingerprint serialized the whole partial with `format!` on every
/// streaming tool update — and twice per update when the plugin-host bridge
/// observed the same payload. This hashes the same bytes directly into the two
/// `DefaultHasher` passes the dedupe set keys on, so the identities match
/// exactly (`tool_update_fingerprint` is the reference and stays the test
/// seam), with no intermediate allocation.
///
/// Byte-exactness matters beyond tidiness: [`ToolUpdateDedupe`] has one `seen`
/// map, reached both by this digest and by the `record`/`contains` test seam,
/// which keys on `fingerprint_key(&tool_update_fingerprint(..))`. A digest
/// that hashed `tool_call_id` as a `str` would fold the `str` impl's `0xff`
/// terminator into the middle of the sequence and land in a DIFFERENT key
/// space than the seam — silently turning seam assertions into no-ops.
fn tool_update_digest(event: &SdkEvent) -> Option<u128> {
    let SdkEvent::ToolExecutionUpdate {
        tool_call_id,
        partial,
        ..
    } = event
    else {
        return None;
    };
    let partial = stripped_partial(partial);
    Some(fingerprint_u128(|hasher| {
        // Byte-for-byte the sequence `format!("{tool_call_id}\u{1f}{partial}")`
        // hashes: `str::hash` is `write(bytes)` + `write_u8(0xff)`, so the
        // terminator belongs at the END of the whole string, not after the id.
        use std::hash::Hasher as _;
        hasher.write(tool_call_id.as_bytes());
        hasher.write_u8(0x1f);
        write_json_into(partial.as_ref(), hasher);
        hasher.write_u8(0xff);
    }))
}

/// Feed one JSON value's `Display` bytes into `hasher` without building the
/// string. A serialization failure cannot leave a half-mixed digest visible:
/// the value came from a live event, and `Display`/`to_writer` agree on
/// everything serde_json can represent.
fn write_json_into(value: &serde_json::Value, hasher: &mut impl std::hash::Hasher) {
    struct HashWriter<'a, H: std::hash::Hasher>(&'a mut H);
    impl<H: std::hash::Hasher> std::io::Write for HashWriter<'_, H> {
        fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
            self.0.write(bytes);
            Ok(bytes.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }
    let mut writer = HashWriter(hasher);
    // `to_writer` cannot fail on a `Value` into an infallible writer.
    let _ = serde_json::to_writer(&mut writer, value);
}

/// Two independently seeded `DefaultHasher` passes, matching
/// [`fingerprint_key`]'s 128-bit key construction.
fn fingerprint_u128(feed: impl Fn(&mut std::collections::hash_map::DefaultHasher)) -> u128 {
    use std::hash::Hasher as _;
    let mut lower = std::collections::hash_map::DefaultHasher::new();
    feed(&mut lower);
    let mut upper = std::collections::hash_map::DefaultHasher::new();
    upper.write_u8(0xa5);
    feed(&mut upper);
    ((upper.finish() as u128) << 64) | lower.finish() as u128
}

/// Record a `ToolExecutionUpdate` the loop projection is about to deliver as
/// this run's authoritative copy. A later bridge push of the same update is
/// then skipped. Called only while a prompt stream is attached.
pub(crate) fn record_loop_tool_update(sink: &SharedSink, event: &SdkEvent) {
    let Some(digest) = tool_update_digest(event) else {
        return;
    };
    sink.lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .loop_tool_updates
        .record_digest(digest);
}

/// Deliver one loop-projected `ToolExecutionUpdate` and record its
/// fingerprint ONLY when the event actually entered the run channel.
///
/// Recording a `try_send`-dropped update was a lost-update bug: the bridge
/// copy of the SAME update arrives later through the plugin fan-out, sees the
/// recorded fingerprint, and is suppressed — leaving zero copies under a full
/// channel (exactly-once stress: 4268/4500 delivered). Under backpressure the
/// bridge is the remaining delivery path, so a dropped loop copy must NOT be
/// recorded. Send and record happen under the sink lock (the bridge takes the
/// same lock), keeping the pair atomic: no bridge copy can observe the
/// fingerprint before the send decision, and a successful send is never
/// re-delivered by the bridge.
///
/// `#[doc(hidden)] pub`: asserted directly by
/// `tests/suites/sdk_event_units.rs` (backpressure exactly-once).
#[doc(hidden)]
pub fn deliver_loop_tool_update(sink: &SharedSink, event: SdkEvent) -> bool {
    let digest = tool_update_digest(&event);
    let mut guard = sink
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    if guard.sender.is_none() {
        return false;
    }
    let sent = {
        // `is_none()` returned above, so the sender is present; binding it with
        // `let ... else` keeps the gate's no-`expect` rule without a panic path.
        let Some(sender) = guard.sender.as_ref() else {
            return false;
        };
        sender.try_send(event).is_ok()
    };
    if sent {
        if let Some(digest) = digest {
            guard.loop_tool_updates.record_digest(digest);
        }
    }
    sent
}

/// Push a plugin-host `tool_execution_update` to the live sink unless the
/// loop projection already delivered that exact update during this run.
///
/// The loop's `AgentEvent::ToolExecutionUpdate` (top-level AND nested calls)
/// is authoritative: it carries the clean tool-defined partial and is pushed
/// synchronously in source order. The plugin-host fan-out observes the same
/// update as a plugin event; only updates with no loop counterpart
/// (plugin-service `update`, tool-service execution) are forwarded here.
///
/// `#[doc(hidden)] pub`: asserted directly by
/// `tests/suites/sdk_event_units.rs` (backpressure exactly-once).
#[doc(hidden)]
pub fn push_tool_update_from_bridge<F>(sink: &SharedSink, project: F)
where
    F: FnOnce() -> Option<SdkEvent>,
{
    let guard = sink
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    if guard.sender.is_none() {
        return;
    }
    let Some(event) = project() else {
        return;
    };
    if let Some(digest) = tool_update_digest(&event) {
        if guard.loop_tool_updates.contains_digest(digest) {
            return;
        }
    }
    if let Some(sender) = guard.sender.as_ref() {
        let _ = sender.try_send(event);
    }
}

/// Project a plugin-host `tool_execution_update` payload into an SDK event.
///
/// The host payload carries the scheduler-stamped snapshot as
/// `partialResult`; the SDK event keeps the same shape the loop projection
/// produces: identity fields on the event, the clean tool-defined partial in
/// `partial`.
pub(crate) fn tool_update_event(payload: &JsonValue) -> Option<SdkEvent> {
    let raw = payload.get("partialResult")?;
    let parts = crate::agent::tool_execution::tool_update_parts(raw);
    Some(SdkEvent::ToolExecutionUpdate {
        tool_call_id: payload
            .get("toolCallId")
            .and_then(JsonValue::as_str)
            .map(str::to_owned)
            .unwrap_or(parts.call_id),
        tool_name: payload
            .get("toolName")
            .and_then(JsonValue::as_str)
            .map(str::to_owned)
            .or_else(|| (!parts.tool_name.is_empty()).then_some(parts.tool_name)),
        parent_call_id: payload
            .get("parentToolCallId")
            .and_then(JsonValue::as_str)
            .map(str::to_owned)
            .or(parts.parent_call_id),
        args: payload.get("args").cloned().unwrap_or(parts.args),
        partial: parts.partial,
    })
}

/// Internal plugin that rides the unified plugin dispatch and forwards
/// `tool_execution_update` events to the live SDK sink. Registered
/// automatically by every SDK-built agent (last in the plugin order).
pub(crate) struct SdkBridgePlugin {
    info: PluginInfo,
    sink: SharedSink,
}

impl SdkBridgePlugin {
    pub fn new(sink: SharedSink) -> Self {
        Self {
            info: PluginInfo::inline("pir-sdk-bridge"),
            sink,
        }
    }
}

impl AgentPlugin for SdkBridgePlugin {
    fn info(&self) -> &PluginInfo {
        &self.info
    }

    fn events(&self) -> EventInterest {
        EventInterest::List(vec!["tool_execution_update".to_owned()])
    }

    fn on_event<'a>(&'a self, event: PluginEvent<'a>) -> PluginFuture<'a, PluginEventOutcome> {
        // Check the event name BEFORE touching the payload: this plugin is
        // attached to every SDK agent and (under the unified dispatch) is
        // handed every event, including `session_tree` whose payload is the
        // whole session forest. Cloning the payload first made every SDK
        // agent a deep-clone consumer of the tree; the borrow parse below
        // costs nothing for unrelated events.
        if event.name.as_ref() == "tool_execution_update" {
            push_tool_update_from_bridge(&self.sink, || tool_update_event(event.payload));
        }
        Box::pin(async { PluginEventOutcome::None })
    }
}
