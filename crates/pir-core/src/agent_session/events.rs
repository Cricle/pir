use super::*;

// ---------------------------------------------------------------------------
// Session-level events outside the agent-loop event enum (upstream
// `AgentSessionEvent` additions: queue_update / compaction_start /
// compaction_end / bash_execution_update / auto_retry_start /
// auto_retry_end, agent-session.ts:196-237)
// ---------------------------------------------------------------------------

/// Handler for [`SessionEvent`] values (upstream `session.subscribe`).
pub type SessionEventHandler = Arc<dyn Fn(SessionEvent) + Send + Sync>;

/// What an `entry_appended` subscriber actually consumes. The producer asks
/// this before cloning the message and building the wire `SessionEntry`, so a
/// host that only renders user messages never forces assistant/toolResult
/// payloads into existence (RSS-A).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SessionEventInterest {
    /// Every `entry_appended` entry (print/RPC/SDK default).
    All,
    /// Only user message entries with visible text (the TUI transcript
    /// bridge; assistant/toolResult entries are already streamed live).
    EntryAppendedUserOnly,
    /// The event is delivered elsewhere (the native plugin bridge owns its
    /// own direct dispatch and must never count as an append consumer).
    #[doc(hidden)]
    EntryAppendedNever,
}

impl SessionEventInterest {
    /// Whether this subscriber needs `entry_appended` materialized for
    /// `message`. Called BEFORE `message.clone()` / `message_json`, so a
    /// `false` answer keeps the message on its move-only path.
    pub fn wants_entry_appended(self, message: &Message) -> bool {
        match self {
            Self::All => true,
            Self::EntryAppendedNever => false,
            Self::EntryAppendedUserOnly => {
                let Message::User(user) = message else {
                    return false;
                };
                user.content.iter().any(|block| match block {
                    ContentBlock::Text(text) => !text.text.is_empty(),
                    _ => false,
                })
            }
        }
    }
}

/// Number of `entry_appended` wire payloads built from a message (dispatch
/// only, not storage). Test/observability seam for the RSS-A gate.
static ENTRY_APPENDED_WIRE_BUILDS: std::sync::atomic::AtomicUsize =
    std::sync::atomic::AtomicUsize::new(0);

#[doc(hidden)]
pub fn entry_appended_wire_builds() -> usize {
    ENTRY_APPENDED_WIRE_BUILDS.load(std::sync::atomic::Ordering::Relaxed)
}

#[doc(hidden)]
pub fn reset_entry_appended_wire_builds() {
    ENTRY_APPENDED_WIRE_BUILDS.store(0, std::sync::atomic::Ordering::Relaxed);
}

pub fn note_entry_appended_wire_build() {
    ENTRY_APPENDED_WIRE_BUILDS.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
}

/// One session-level event emitted outside the agent loop's [`AgentEvent`]
/// stream (upstream `AgentSessionEvent`, agent-session.ts:196-237). Hosts
/// subscribe with [`AgentSession::on_session_event`]; the RPC host forwards
/// every event to the stdout protocol (modes/json-event.ts
/// `JsonAgentSessionEvent`).
// Events are short-lived one-shot values built at dispatch points; boxing the
// large variant would add an allocation per tool completion without a measured
// benefit, so the public enum shape stays as-is.
#[allow(clippy::large_enum_variant)]
#[derive(Debug, Clone)]
pub enum SessionEvent {
    /// The steering/follow-up queues changed (upstream `queue_update`,
    /// agent-session.ts:1047): both queues' full pending texts.
    QueueUpdate {
        steering: Vec<String>,
        follow_up: Vec<String>,
        /// Texts delivered by THIS update (internal host signal; not part of
        /// the upstream `queue_update` wire shape). The TUI uses it to add
        /// the user bubble exactly when the message is actually delivered.
        delivered_steering: Vec<String>,
        delivered_follow_up: Vec<String>,
    },
    /// A compaction run started (upstream `compaction_start`,
    /// agent-session.ts:2767/3119).
    CompactionStart {
        /// `manual` | `threshold` | `overflow` (upstream `reason`).
        reason: &'static str,
    },
    /// A compaction run finished (upstream `compaction_end`,
    /// agent-session.ts:2878/2891/3024/3205/3222).
    CompactionEnd {
        reason: &'static str,
        /// The compaction result on success (upstream `CompactionResult` |
        /// undefined), pre-serialized in its upstream wire shape.
        result: Option<JsonValue>,
        aborted: bool,
        will_retry: bool,
        error_message: Option<String>,
    },
    /// The whole prompt run settled (upstream `agent_settled`,
    /// AgentSessionEvent union agent-session.ts:203; emitted from
    /// agent-session.ts:1084-1085): after every low-level loop run,
    /// `agent_before_settle` continuation, and overflow recovery, on SUCCESS
    /// and FAILURE alike.
    AgentSettled {
        /// Whether the run stopped because it was aborted.
        aborted: bool,
    },
    /// One entry was appended to the session transcript (upstream
    /// `entry_appended`, AgentSessionEvent union agent-session.ts:210;
    /// emitted at agent-session.ts:496/834/1027/1269/3470).
    EntryAppended {
        /// The appended `SessionEntry` in its upstream wire shape
        /// (`{id, message}` for message entries).
        entry: JsonValue,
    },
    /// The session's display name changed (upstream `session_info_changed`,
    /// AgentSessionEvent union agent-session.ts:211; emitted from
    /// agent-session.ts:4004): `name` is the session's current name, `None`
    /// when it was cleared (the wire omits the field, matching upstream's
    /// `JSON.stringify` of `name: undefined`).
    SessionInfoChanged {
        /// The session's final name; `None` = cleared.
        name: Option<String>,
    },
    /// The in-memory transcript of a STORE-LESS session was trimmed because it
    /// crossed an ephemeral history cap (PIR-BIN-075).
    ///
    /// pir bounds a session with no session store (RPC `--no-session`, an
    /// embedded SDK agent built without storage) so a process that runs for
    /// months cannot grow without limit. That bound is a pir-only behaviour
    /// (upstream `SessionManager.inMemory` keeps the whole conversation), so
    /// every drop is announced instead of happening silently: this event, one
    /// `pir: warning:` stderr/log line from the same emit, and the
    /// `historyTrimmed` fields on `get_state`/`get_session_stats`. Persisted
    /// sessions never emit it (their history is bounded by storage and
    /// compaction, not by this window).
    HistoryTrimmed {
        /// How many of the OLDEST messages this trim dropped.
        dropped_messages: usize,
        /// Messages retained after the trim.
        retained_messages: usize,
        /// The message-count cap that was in force.
        max_messages: usize,
        /// The estimated-token cap that was in force.
        max_tokens: u64,
        /// Which cap forced this trim: `"messages"` or `"tokens"`.
        reason: &'static str,
        /// Cumulative messages dropped by every trim of this session so far.
        total_dropped_messages: usize,
    },
    /// The effective thinking level changed (upstream
    /// `thinking_level_changed`, AgentSessionEvent union
    /// agent-session.ts:212; emitted from agent-session.ts:2692).
    ThinkingLevelChanged {
        /// The new effective level in its wire form (`ThinkingLevel`, e.g.
        /// `"high"`).
        level: String,
    },
    /// One streaming chunk of an out-of-loop bash execution (upstream
    /// `bash_execution_update`, agent-session.ts:3862).
    BashExecutionUpdate {
        /// The command id (upstream `options.id`; the RPC request id).
        id: Option<String>,
        delta: String,
    },
    /// A background tool call finished, after the turn that started it
    /// (`TOOL-BACKGROUND-SCOPE.md` §2.4.3). The batch that requested the call
    /// already answered with a placeholder; this event carries the REAL
    /// result so hosts can replace the pending block in place.
    BackgroundToolEnd {
        /// Provider tool-call id of the detached call.
        call_id: String,
        /// Tool name.
        tool_name: String,
        /// The requesting call id when another tool made the detached call
        /// (`ctx.executeTool` with `background: true`); `None` for
        /// model-issued calls. Serialized as `parentToolCallId` when present,
        /// the same attribution the nested start/end frames carry.
        parent_call_id: Option<String>,
        /// Whether the real result is an error.
        is_error: bool,
        /// Monotonic execution duration of the real call.
        duration_ms: Option<u64>,
        /// The real result's text output.
        output: String,
        /// The real result's image blocks, carried so a host can rebuild the
        /// full `AgentToolResult` content rather than only `output`;
        /// serialized as `images` when non-empty.
        images: Vec<pir_ai_types::ImageContent>,
        /// The real result's `details` payload, verbatim.
        details: Option<JsonValue>,
        /// The real result's `structuredContent` payload, verbatim.
        structured_content: Option<JsonValue>,
        /// The completion's usage: the `afterToolCall` hook's report for the
        /// real result (the detached execution carries it past the turn),
        /// replaced by a `tool_result` handler's report when that handler
        /// returns a parseable one — the same precedence a foreground
        /// tool-result message applies (upstream `afterResult.usage ??
        /// result.usage`). A background result has no `ToolResultMessage` to
        /// carry usage, so the completion event and the persisted
        /// `backgroundToolResult` entry details are its carriers. Serialized
        /// as `usage` when present; `None` when neither reported one (or the
        /// handler's value was unparseable).
        usage: Option<pir_ai_types::Usage>,
    },
    /// A transport retry was scheduled (upstream `auto_retry_start`,
    /// agent-session.ts:220/3804): fired by the request's retry wait before
    /// the backoff sleep, with the 1-based retry ordinal and the
    /// post-`Retry-After` delay.
    AutoRetryStart {
        /// 1-based ordinal of the retry about to run (upstream `attempt`).
        attempt: u32,
        /// The configured retry budget (upstream `maxAttempts`).
        max_attempts: u32,
        /// The wait before the retry (upstream `delayMs`).
        delay_ms: u64,
        /// The error that triggered the retry (upstream `errorMessage`).
        error_message: String,
    },
    /// A retried request resolved (upstream `auto_retry_end`,
    /// agent-session.ts:221/1181/1961/3776): `success` with the retry ordinal
    /// that succeeded, or the final failure / `"Retry cancelled"`.
    AutoRetryEnd {
        /// Whether the retried request eventually succeeded.
        success: bool,
        /// The retry ordinal that succeeded / the number of retries
        /// scheduled (upstream `attempt`).
        attempt: u32,
        /// The final error (upstream `finalError`); `None` on success.
        final_error: Option<String>,
    },
    /// A compaction/branch-summary retry was scheduled (upstream
    /// `summarization_retry_scheduled`, agent-session.ts:223-229/3785-3793):
    /// emitted before the backoff of the summarizer call's own retry.
    SummarizationRetryScheduled {
        /// 1-based retry ordinal (upstream `attempt`).
        attempt: u32,
        /// The summarizer retry budget (upstream `maxAttempts`).
        max_attempts: u32,
        /// The backoff about to be slept (upstream `delayMs`).
        delay_ms: u64,
        /// The error that triggered the retry (upstream `errorMessage`).
        error_message: String,
    },
    /// The backoff elapsed and the summarizer call is being re-issued
    /// (upstream `summarization_retry_attempt_start`, agent-session.ts:230-235).
    SummarizationRetryAttemptStart {
        /// Which summarizer owns the retry (upstream `source`).
        source: SummarizationRetrySource,
    },
    /// The summarizer retry loop closed (upstream
    /// `summarization_retry_finished`, agent-session.ts:236/3800-3802).
    SummarizationRetryFinished,
}

/// The summarizer a retry belongs to (upstream
/// `summarization_retry_attempt_start.source` plus `reason` for compaction).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SummarizationRetrySource {
    /// The `/tree` branch summarizer.
    BranchSummary,
    /// A manual/threshold/overflow compaction summary.
    Compaction {
        /// `manual` | `threshold` | `overflow`.
        reason: &'static str,
    },
}

/// Serialize one [`SessionEvent`] into its upstream JSON wire shape (camelCase
/// fields; `undefined` fields stay omitted, exactly like upstream's
/// `JSON.stringify` of the event objects).
pub fn session_event_to_json(event: &SessionEvent) -> JsonValue {
    use serde_json::json;
    match event {
        SessionEvent::QueueUpdate {
            steering,
            follow_up,
            ..
        } => json!({
            "type": "queue_update",
            "steering": steering,
            "followUp": follow_up,
        }),
        SessionEvent::CompactionStart { reason } => json!({
            "type": "compaction_start",
            "reason": reason,
        }),
        SessionEvent::CompactionEnd {
            reason,
            result,
            aborted,
            will_retry,
            error_message,
        } => {
            let mut value = json!({
                "type": "compaction_end",
                "reason": reason,
                "result": result,
                "aborted": aborted,
                "willRetry": will_retry,
            });
            if let Some(message) = error_message {
                value["errorMessage"] = json!(message);
            }
            value
        }
        SessionEvent::AgentSettled { aborted } => json!({
            // Exact upstream `agent_settled` shape (agent-session.ts:203).
            "type": "agent_settled",
            "aborted": aborted,
        }),
        SessionEvent::EntryAppended { entry } => json!({
            // Exact upstream `entry_appended` shape (agent-session.ts:210).
            "type": "entry_appended",
            "entry": entry,
        }),
        SessionEvent::SessionInfoChanged { name } => {
            let mut value = json!({ "type": "session_info_changed" });
            // `name` rides only when present (upstream omits `undefined`).
            if let Some(name) = name {
                value["name"] = json!(name);
            }
            value
        }
        SessionEvent::ThinkingLevelChanged { level } => json!({
            // Exact upstream `thinking_level_changed` shape
            // (agent-session.ts:212).
            "type": "thinking_level_changed",
            "level": level,
        }),
        SessionEvent::HistoryTrimmed {
            dropped_messages,
            retained_messages,
            max_messages,
            max_tokens,
            reason,
            total_dropped_messages,
        } => json!({
            // pir-only (no upstream counterpart): the ephemeral-history cap
            // notice (PIR-BIN-075). Camel-case payload fields like every
            // other wire shape here; `reason` names which cap forced the
            // trim so a client can report what was lost.
            "type": "history_trimmed",
            "droppedMessages": dropped_messages,
            "retainedMessages": retained_messages,
            "maxMessages": max_messages,
            "maxTokens": max_tokens,
            "reason": reason,
            "totalDroppedMessages": total_dropped_messages,
        }),
        SessionEvent::BashExecutionUpdate { id, delta } => {
            let mut value = json!({
                "type": "bash_execution_update",
                "delta": delta,
            });
            if let Some(id) = id {
                value["id"] = json!(id);
            }
            value
        }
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
        } => {
            // snake_case `type` mirrors the other out-of-loop events; the
            // payload fields are camelCase like every wire shape here.
            let mut value = json!({
                "type": "background_tool_end",
                "callId": call_id,
                "toolName": tool_name,
                "isError": is_error,
                "output": output,
            });
            if let Some(parent) = parent_call_id {
                value["parentToolCallId"] = json!(parent);
            }
            if let Some(duration_ms) = duration_ms {
                value["durationMs"] = json!(duration_ms);
            }
            if !images.is_empty() {
                // Upstream result-content block shape (`type: "image"`), so a
                // host can append these to a replacement block's content
                // array without reshaping first.
                value["images"] = JsonValue::Array(
                    images
                        .iter()
                        .map(|image| {
                            json!({
                                "type": "image",
                                "data": image.data,
                                "mimeType": image.mime_type,
                            })
                        })
                        .collect(),
                );
            }
            if let Some(details) = details {
                value["details"] = details.clone();
            }
            if let Some(structured) = structured_content {
                value["structuredContent"] = structured.clone();
            }
            if let Some(usage) = usage {
                // The `ToolResultMessage.usage` wire shape (camelCase Usage,
                // cost included), so a host can attribute the completion's
                // reported usage exactly like a foreground result's.
                value["usage"] = json!(usage);
            }
            value
        }
        SessionEvent::AutoRetryStart {
            attempt,
            max_attempts,
            delay_ms,
            error_message,
        } => json!({
            // Exact upstream `auto_retry_start` shape (agent-session.ts:220).
            "type": "auto_retry_start",
            "attempt": attempt,
            "maxAttempts": max_attempts,
            "delayMs": delay_ms,
            "errorMessage": error_message,
        }),
        SessionEvent::AutoRetryEnd {
            success,
            attempt,
            final_error,
        } => {
            let mut value = json!({
                "type": "auto_retry_end",
                "success": success,
                "attempt": attempt,
            });
            // `finalError` rides only when present (upstream omits `undefined`,
            // exactly like the `errorMessage` handling on `compaction_end`).
            if let Some(error) = final_error {
                value["finalError"] = json!(error);
            }
            value
        }
        SessionEvent::SummarizationRetryScheduled {
            attempt,
            max_attempts,
            delay_ms,
            error_message,
        } => json!({
            // Exact upstream `summarization_retry_scheduled` shape
            // (agent-session.ts:223-229).
            "type": "summarization_retry_scheduled",
            "attempt": attempt,
            "maxAttempts": max_attempts,
            "delayMs": delay_ms,
            "errorMessage": error_message,
        }),
        SessionEvent::SummarizationRetryAttemptStart { source } => match source {
            // Upstream union: `{source: "branchSummary"}` or
            // `{source: "compaction", reason}` (agent-session.ts:230-235).
            SummarizationRetrySource::BranchSummary => json!({
                "type": "summarization_retry_attempt_start",
                "source": "branchSummary",
            }),
            SummarizationRetrySource::Compaction { reason } => json!({
                "type": "summarization_retry_attempt_start",
                "source": "compaction",
                "reason": reason,
            }),
        },
        SessionEvent::SummarizationRetryFinished => json!({
            // Exact upstream `summarization_retry_finished` shape
            // (agent-session.ts:236).
            "type": "summarization_retry_finished",
        }),
    }
}

/// Borrowed serialization view of [`SessionEvent`]: the exact wire bytes of
/// [`session_event_to_json`], written straight from the borrowed event.
///
/// The RPC and JSON print bridges stream every session event to one line
/// (`entry_appended` carries the whole appended message); serializing through
/// the `Value` shape materializes the payload as an owned tree first
/// (`PIR-BIN-099`). This view serializes the same fields in the same order
/// (the crate builds `serde_json` with `preserve_order`, so the `json!`
/// insertion order IS the wire order, and optional keys are appended exactly
/// where the old post-inserts placed them), so the line comes out
/// byte-identical. Pinned per event by
/// `tests/json_stream_wire.rs::every_session_event_line_matches_the_value_construction`.
pub struct SessionEventWire<'a> {
    event: &'a SessionEvent,
}

impl<'a> SessionEventWire<'a> {
    pub fn new(event: &'a SessionEvent) -> Self {
        Self { event }
    }
}

/// One `background_tool_end` image block in its upstream result-content shape
/// (`{"type":"image","data","mimeType"}`, the projection the `Value`
/// construction builds field for field).
struct ImageBlockWire<'a>(&'a pir_ai_types::ImageContent);

impl serde::Serialize for ImageBlockWire<'_> {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        use serde::ser::SerializeMap;
        let mut map = serializer.serialize_map(Some(3))?;
        map.serialize_entry("type", "image")?;
        map.serialize_entry("data", &self.0.data)?;
        map.serialize_entry("mimeType", &self.0.mime_type)?;
        map.end()
    }
}

/// Borrowed `images` array view (the `Value` construction's array of
/// `{"type":"image",...}` projections).
struct ImageBlocksWire<'a>(&'a [pir_ai_types::ImageContent]);

impl serde::Serialize for ImageBlocksWire<'_> {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.collect_seq(self.0.iter().map(ImageBlockWire))
    }
}

impl serde::Serialize for SessionEventWire<'_> {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        use serde::ser::SerializeMap;
        match self.event {
            SessionEvent::QueueUpdate {
                steering,
                follow_up,
                ..
            } => {
                let mut map = serializer.serialize_map(Some(3))?;
                map.serialize_entry("type", "queue_update")?;
                map.serialize_entry("steering", steering)?;
                map.serialize_entry("followUp", follow_up)?;
                map.end()
            }
            SessionEvent::CompactionStart { reason } => {
                let mut map = serializer.serialize_map(Some(2))?;
                map.serialize_entry("type", "compaction_start")?;
                map.serialize_entry("reason", reason)?;
                map.end()
            }
            SessionEvent::CompactionEnd {
                reason,
                result,
                aborted,
                will_retry,
                error_message,
            } => {
                let mut map =
                    serializer.serialize_map(Some(if error_message.is_some() { 6 } else { 5 }))?;
                map.serialize_entry("type", "compaction_end")?;
                map.serialize_entry("reason", reason)?;
                map.serialize_entry("result", result)?;
                map.serialize_entry("aborted", aborted)?;
                map.serialize_entry("willRetry", will_retry)?;
                if let Some(message) = error_message {
                    map.serialize_entry("errorMessage", message)?;
                }
                map.end()
            }
            SessionEvent::AgentSettled { aborted } => {
                let mut map = serializer.serialize_map(Some(2))?;
                map.serialize_entry("type", "agent_settled")?;
                map.serialize_entry("aborted", aborted)?;
                map.end()
            }
            SessionEvent::EntryAppended { entry } => {
                let mut map = serializer.serialize_map(Some(2))?;
                map.serialize_entry("type", "entry_appended")?;
                map.serialize_entry("entry", entry)?;
                map.end()
            }
            SessionEvent::SessionInfoChanged { name } => {
                let mut map = serializer.serialize_map(Some(if name.is_some() { 2 } else { 1 }))?;
                map.serialize_entry("type", "session_info_changed")?;
                if let Some(name) = name {
                    map.serialize_entry("name", name)?;
                }
                map.end()
            }
            SessionEvent::ThinkingLevelChanged { level } => {
                let mut map = serializer.serialize_map(Some(2))?;
                map.serialize_entry("type", "thinking_level_changed")?;
                map.serialize_entry("level", level)?;
                map.end()
            }
            SessionEvent::HistoryTrimmed {
                dropped_messages,
                retained_messages,
                max_messages,
                max_tokens,
                reason,
                total_dropped_messages,
            } => {
                let mut map = serializer.serialize_map(Some(7))?;
                map.serialize_entry("type", "history_trimmed")?;
                map.serialize_entry("droppedMessages", dropped_messages)?;
                map.serialize_entry("retainedMessages", retained_messages)?;
                map.serialize_entry("maxMessages", max_messages)?;
                map.serialize_entry("maxTokens", max_tokens)?;
                map.serialize_entry("reason", reason)?;
                map.serialize_entry("totalDroppedMessages", total_dropped_messages)?;
                map.end()
            }
            SessionEvent::BashExecutionUpdate { id, delta } => {
                let mut map = serializer.serialize_map(Some(if id.is_some() { 3 } else { 2 }))?;
                map.serialize_entry("type", "bash_execution_update")?;
                map.serialize_entry("delta", delta)?;
                if let Some(id) = id {
                    map.serialize_entry("id", id)?;
                }
                map.end()
            }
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
            } => {
                let optional = parent_call_id.is_some() as usize
                    + duration_ms.is_some() as usize
                    + (!images.is_empty()) as usize
                    + details.is_some() as usize
                    + structured_content.is_some() as usize
                    + usage.is_some() as usize;
                let mut map = serializer.serialize_map(Some(5 + optional))?;
                map.serialize_entry("type", "background_tool_end")?;
                map.serialize_entry("callId", call_id)?;
                map.serialize_entry("toolName", tool_name)?;
                map.serialize_entry("isError", is_error)?;
                map.serialize_entry("output", output)?;
                if let Some(parent) = parent_call_id {
                    map.serialize_entry("parentToolCallId", parent)?;
                }
                if let Some(duration_ms) = duration_ms {
                    map.serialize_entry("durationMs", duration_ms)?;
                }
                if !images.is_empty() {
                    map.serialize_entry("images", &ImageBlocksWire(images))?;
                }
                if let Some(details) = details {
                    map.serialize_entry("details", details)?;
                }
                if let Some(structured) = structured_content {
                    map.serialize_entry("structuredContent", structured)?;
                }
                if let Some(usage) = usage {
                    map.serialize_entry("usage", usage)?;
                }
                map.end()
            }
            SessionEvent::AutoRetryStart {
                attempt,
                max_attempts,
                delay_ms,
                error_message,
            } => {
                let mut map = serializer.serialize_map(Some(5))?;
                map.serialize_entry("type", "auto_retry_start")?;
                map.serialize_entry("attempt", attempt)?;
                map.serialize_entry("maxAttempts", max_attempts)?;
                map.serialize_entry("delayMs", delay_ms)?;
                map.serialize_entry("errorMessage", error_message)?;
                map.end()
            }
            SessionEvent::AutoRetryEnd {
                success,
                attempt,
                final_error,
            } => {
                let mut map =
                    serializer.serialize_map(Some(if final_error.is_some() { 4 } else { 3 }))?;
                map.serialize_entry("type", "auto_retry_end")?;
                map.serialize_entry("success", success)?;
                map.serialize_entry("attempt", attempt)?;
                if let Some(error) = final_error {
                    map.serialize_entry("finalError", error)?;
                }
                map.end()
            }
            SessionEvent::SummarizationRetryScheduled {
                attempt,
                max_attempts,
                delay_ms,
                error_message,
            } => {
                let mut map = serializer.serialize_map(Some(5))?;
                map.serialize_entry("type", "summarization_retry_scheduled")?;
                map.serialize_entry("attempt", attempt)?;
                map.serialize_entry("maxAttempts", max_attempts)?;
                map.serialize_entry("delayMs", delay_ms)?;
                map.serialize_entry("errorMessage", error_message)?;
                map.end()
            }
            SessionEvent::SummarizationRetryAttemptStart { source } => match source {
                SummarizationRetrySource::BranchSummary => {
                    let mut map = serializer.serialize_map(Some(2))?;
                    map.serialize_entry("type", "summarization_retry_attempt_start")?;
                    map.serialize_entry("source", "branchSummary")?;
                    map.end()
                }
                SummarizationRetrySource::Compaction { reason } => {
                    let mut map = serializer.serialize_map(Some(3))?;
                    map.serialize_entry("type", "summarization_retry_attempt_start")?;
                    map.serialize_entry("source", "compaction")?;
                    map.serialize_entry("reason", reason)?;
                    map.end()
                }
            },
            SessionEvent::SummarizationRetryFinished => {
                let mut map = serializer.serialize_map(Some(1))?;
                map.serialize_entry("type", "summarization_retry_finished")?;
                map.end()
            }
        }
    }
}

impl SessionEvent {
    /// Upper bound of the line [`to_session_event_line`] will produce for
    /// this event. Used to pre-size the output buffer before serializing:
    /// without it `serde_json::to_string` starts at 128 bytes and doubles, so
    /// a 200 KB `entry_appended` line asks the allocator for ~0.4 MB across
    /// its growth steps (`PIR-BIN-099`'s remaining session-face term) and
    /// copies the payload again on every growth. The bound never affects the
    /// wire bytes — a shorter estimate only means the serializer grows as
    /// before.
    ///
    /// Every arm mirrors the wire view's fields: exact JSON-escaped string
    /// lengths via [`crate::coding_agent::json::json_string_len`], `Value`
    /// payloads (`entry`, `result`, `details`, `structuredContent`) via
    /// [`crate::coding_agent::json::json_value_len`], and a fixed budget for
    /// the bounded scalar/envelope fields each arm spells out.
    ///
    /// Hidden-public so the session-line capacity contract can be pinned
    /// from `tests/json_stream_wire.rs` (inline tests are forbidden in
    /// `src/`).
    #[doc(hidden)]
    pub fn wire_size_hint(&self) -> usize {
        use crate::coding_agent::json::{json_string_len, json_value_len};

        /// Serialized length of one JSON array of strings (brackets, commas
        /// and quotes included).
        fn string_array_len(items: &[String]) -> usize {
            2 + items.len().saturating_sub(1)
                + items
                    .iter()
                    .map(|item| json_string_len(item))
                    .sum::<usize>()
        }

        let hint = match self {
            SessionEvent::QueueUpdate {
                steering,
                follow_up,
                ..
            } => 64 + string_array_len(steering) + string_array_len(follow_up),
            SessionEvent::CompactionStart { reason } => 64 + json_string_len(reason),
            SessionEvent::CompactionEnd {
                reason,
                result,
                error_message,
                ..
            } => {
                128 + json_string_len(reason)
                    + result.as_ref().map_or(8, json_value_len)
                    + error_message
                        .as_ref()
                        .map_or(0, |message| json_string_len(message) + 16)
            }
            SessionEvent::AgentSettled { .. } => 64,
            SessionEvent::EntryAppended { entry } => 64 + json_value_len(entry),
            SessionEvent::SessionInfoChanged { name } => {
                64 + name.as_ref().map_or(0, |name| json_string_len(name) + 16)
            }
            // Six `usize`/`u64` counters (at most 20 decimal digits each) plus
            // the `reason` tag and the key envelope: 256 is a safe budget.
            SessionEvent::HistoryTrimmed { reason, .. } => 256 + json_string_len(reason),
            SessionEvent::ThinkingLevelChanged { level } => 64 + json_string_len(level),
            SessionEvent::BashExecutionUpdate { id, delta } => {
                64 + json_string_len(delta) + id.as_ref().map_or(0, |id| json_string_len(id) + 16)
            }
            SessionEvent::BackgroundToolEnd {
                call_id,
                tool_name,
                parent_call_id,
                duration_ms,
                output,
                images,
                details,
                structured_content,
                usage,
                ..
            } => {
                let mut len = 128
                    + json_string_len(call_id)
                    + json_string_len(tool_name)
                    + json_string_len(output);
                if let Some(parent) = parent_call_id {
                    len += json_string_len(parent) + 24; // key + ':'
                }
                if duration_ms.is_some() {
                    len += 40; // key + ':' + up to 20 digits
                }
                if !images.is_empty() {
                    len += 2 + images.len().saturating_sub(1); // '[' ']' commas
                    for image in images {
                        // `{"type":"image","data":..,"mimeType":..}`
                        len +=
                            48 + json_string_len(&image.data) + json_string_len(&image.mime_type);
                    }
                }
                if let Some(details) = details {
                    len += json_value_len(details) + 16;
                }
                if let Some(structured) = structured_content {
                    len += json_value_len(structured) + 24;
                }
                if usage.is_some() {
                    // `Usage` is a bounded set of `u64`/`f64` scalars (seven
                    // counters, five cost rates, one flag): 512 covers its
                    // widest serialization.
                    len += 512;
                }
                len
            }
            SessionEvent::AutoRetryStart { error_message, .. } => {
                160 + json_string_len(error_message)
            }
            SessionEvent::AutoRetryEnd { final_error, .. } => {
                128 + final_error
                    .as_ref()
                    .map_or(0, |error| json_string_len(error) + 16)
            }
            SessionEvent::SummarizationRetryScheduled { error_message, .. } => {
                192 + json_string_len(error_message)
            }
            SessionEvent::SummarizationRetryAttemptStart { source } => match source {
                SummarizationRetrySource::BranchSummary => 96,
                SummarizationRetrySource::Compaction { reason } => 96 + json_string_len(reason),
            },
            SessionEvent::SummarizationRetryFinished => 64,
        };
        // Safety slack for the fixed envelope fields (flags, turn counters)
        // the per-variant sums do not spell out. Kept small and proportional,
        // exactly like the agent-event hint: a fixed kilobyte per event would
        // itself become the dominant cost of a run with many small events.
        hint.saturating_add(64 + hint / 32)
    }
}

/// Serialize one session event straight to its wire line, byte-identical to
/// `serde_json::to_string(&session_event_to_json(event))` (pinned by
/// `tests/json_stream_wire.rs::every_session_event_line_matches_the_value_construction`),
/// without the intermediate `Value` (the session bridge seam, `PIR-BIN-099`).
///
/// The line buffer is pre-sized from [`SessionEvent::wire_size_hint`] so the
/// payload is not copied again by `String` growth (the `entry_appended`
/// follow-up w2 measured on the agent-event line); the hint only chooses the
/// capacity, serde_json still produces every byte.
#[doc(hidden)]
pub fn to_session_event_line(event: &SessionEvent) -> Result<String, serde_json::Error> {
    let mut buffer = Vec::with_capacity(event.wire_size_hint());
    serde_json::to_writer(&mut buffer, &SessionEventWire::new(event))?;
    // serde_json only ever writes valid UTF-8 for `Serialize` inputs; the
    // checked conversion keeps the function panic-free (and needs no unsafe).
    String::from_utf8(buffer).map_err(|error| {
        serde_json::Error::io(std::io::Error::new(std::io::ErrorKind::InvalidData, error))
    })
}

/// Build the summarizer-retry observer the compaction module calls
/// (upstream `_summarizationRetryCallbacks`, agent-session.ts:3781-3804).
///
/// The observer maps the compaction module's retry transitions onto
/// [`SessionEvent`] and fans them out through the session's existing event
/// channel, so hosts that never touch the compaction internals (RPC, TUI,
/// embedders) observe the lifecycle with the upstream wire shapes.
pub fn summarization_retry_observer(
    handlers: &Arc<notifications::SessionEventHandlers>,
    source: SummarizationRetrySource,
) -> crate::compaction::SummarizationRetryObserver {
    let events = Arc::clone(handlers);
    Arc::new(move |event| {
        let session_event = match event {
            crate::compaction::SummarizationRetryEvent::Scheduled {
                attempt,
                max_attempts,
                delay_ms,
                error_message,
            } => SessionEvent::SummarizationRetryScheduled {
                attempt,
                max_attempts,
                delay_ms,
                error_message,
            },
            crate::compaction::SummarizationRetryEvent::AttemptStart => {
                SessionEvent::SummarizationRetryAttemptStart { source }
            }
            crate::compaction::SummarizationRetryEvent::Finished => {
                SessionEvent::SummarizationRetryFinished
            }
        };
        emit_session_event_to(&events, session_event);
    })
}

/// Number of per-handler clones the session-event fan-out performed
/// (dispatch only; the LAST handler takes the event by move). Test seam for
/// the single-subscriber no-clone contract.
static SESSION_EVENT_FANOUT_CLONES: std::sync::atomic::AtomicUsize =
    std::sync::atomic::AtomicUsize::new(0);

#[cfg(test)]
#[doc(hidden)]
pub fn session_event_fanout_clones() -> usize {
    SESSION_EVENT_FANOUT_CLONES.load(Ordering::Relaxed)
}

#[cfg(test)]
#[doc(hidden)]
pub fn reset_session_event_fanout_clones() {
    SESSION_EVENT_FANOUT_CLONES.store(0, Ordering::Relaxed);
}

/// Deliver one [`SessionEvent`] to every subscriber of `handlers` (the
/// snapshot is taken under the lock so a handler that subscribes/unsubscribes
/// re-entrantly cannot deadlock the dispatch).
pub fn emit_session_event_to(
    handlers: &std::sync::RwLock<Vec<SessionEventHandler>>,
    event: SessionEvent,
) {
    let snapshot = handlers
        .read()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .clone();
    // The LAST handler takes the event by value: only the earlier handlers of
    // a multi-handler fan-out pay for their own clone. A host that registers
    // a single subscriber (the RPC stdout bridge folds its terminal-run
    // watchers into one) therefore dispatches without any deep clone.
    let mut pending = snapshot.into_iter().peekable();
    while let Some(handler) = pending.next() {
        if pending.peek().is_none() {
            handler(event);
            return;
        }
        SESSION_EVENT_FANOUT_CLONES.fetch_add(1, Ordering::Relaxed);
        handler(event.clone());
    }
}

impl AgentSession {
    /// Subscribe to the session-level events the agent-loop [`AgentEvent`]
    /// stream cannot carry (upstream `session.subscribe`,
    /// agent-session.ts:1047/205-221/237): `queue_update`,
    /// `compaction_start`, `compaction_end`, `bash_execution_update`,
    /// `agent_settled`, `entry_appended`, `session_info_changed`,
    /// `thinking_level_changed`, and the transport retry lifecycle
    /// (`auto_retry_start` / `auto_retry_end`).
    /// Handlers run synchronously on the emitting task — keep them cheap and
    /// hand off to a channel/thread for anything heavier (the RPC host does
    /// exactly that).
    pub fn on_session_event(&self, handler: SessionEventHandler) {
        self.on_session_event_with_interest(handler, SessionEventInterest::All);
    }

    /// Subscribe with an explicit `entry_appended` interest. The handler still
    /// receives every [`SessionEvent`]; the interest only lets the producer
    /// skip materializing append payloads this subscriber would discard. The
    /// default [`Self::on_session_event`] keeps the historical "wants all"
    /// semantics for print/RPC/SDK hosts.
    pub fn on_session_event_with_interest(
        &self,
        handler: SessionEventHandler,
        interest: SessionEventInterest,
    ) {
        super::notifications::register_session_event_interest(
            &self.session_events,
            &handler,
            interest,
        );
        self.session_events
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .push(handler);
    }

    /// Emit one session-level event to every subscriber (internal seam for
    /// the compaction/queue/bash emission sites).
    pub fn emit_session_event(&self, event: SessionEvent) {
        emit_session_event_to(&self.session_events, event);
    }

    /// Whether any session-level event subscriber wants EVERY
    /// `entry_appended` payload (print/RPC/SDK default). A TUI-only session
    /// registers [`SessionEventInterest::EntryAppendedUserOnly`], so this is
    /// `false` and the assistant/toolResult hot path never clones or
    /// serializes a message just to drop it in the TUI bridge. The native
    /// plugin bridge registers as `EntryAppendedNever` (its direct emit site
    /// owns both plugin faces), so it never counts here.
    pub fn has_session_event_subscribers(&self) -> bool {
        super::notifications::has_entry_appended_all_subscribers(&self.session_events)
    }

    /// Whether at least one subscriber needs the `entry_appended` wire entry
    /// for this exact message (used by the append hot paths before cloning).
    pub fn wants_entry_appended(&self, message: &Message) -> bool {
        super::notifications::entry_appended_subscriber_wants(&self.session_events, message)
    }

    /// Whether a compaction run is in flight (upstream `isCompacting`,
    /// agent-session.ts:1623). Covers manual, threshold, and overflow runs.
    pub fn is_compacting(&self) -> bool {
        self.compacting.load(Ordering::SeqCst)
    }

    /// Whether the session owns its transcript for ANY activity: a prompt run
    /// ([`Self::is_streaming`]) or a compaction run ([`Self::is_compacting`]).
    ///
    /// Hosts must gate lifecycle swaps and new-run submission on this pair,
    /// not on `is_streaming()` alone: a MANUAL compaction claims
    /// `SESSION_COMPACTING` without setting the run state, and a message
    /// appended to the transcript during it can land outside the compaction's
    /// cut point. Steering/follow-up input is still accepted (and queued) in
    /// this state; a direct prompt is rejected until the claim releases.
    pub fn is_busy(&self) -> bool {
        self.is_streaming() || self.is_compacting()
    }
}

/// RAII guard for one compaction run's session-event bookkeeping: flips the
/// `isCompacting` flag on construction and resets it on EVERY exit path, and
/// emits the terminal `compaction_end` when the run's success/cancel paths
/// did not emit one themselves (drop ordering guarantees the end event always
/// follows the `compaction_start`).
pub(super) struct CompactionRunGuard {
    events: Option<Arc<notifications::SessionEventHandlers>>,
    flag: Option<Arc<AtomicBool>>,
    /// `manual` | `threshold` | `overflow`.
    reason: &'static str,
    /// Set by every explicit exit path that already emitted its own
    /// `compaction_end`; the guard then only resets the flag.
    end_emitted: bool,
}

impl CompactionRunGuard {
    /// Start one compaction run: set `isCompacting` and emit
    /// `compaction_start` (upstream `_emit({type: "compaction_start"})`).
    /// `flag`/`events` are `None` for tests and host-less runs (no
    /// subscribers, nothing to flip).
    pub(super) fn start(
        events: Option<Arc<notifications::SessionEventHandlers>>,
        flag: Option<Arc<AtomicBool>>,
        reason: &'static str,
    ) -> Self {
        if let Some(flag) = &flag {
            flag.store(true, Ordering::SeqCst);
        }
        if let Some(events) = &events {
            emit_session_event_to(events, SessionEvent::CompactionStart { reason });
        }
        Self {
            events,
            flag,
            reason,
            end_emitted: false,
        }
    }

    /// Record that the run's terminal `compaction_end` has been emitted
    /// (or that none should be emitted on drop).
    pub(super) fn end_emitted(&mut self) {
        self.end_emitted = true;
    }

    /// Clear the `isCompacting` flag immediately (upstream manual compaction
    /// runs `_clearManualCompactionState()` BEFORE emitting
    /// `compaction_end`, so end listeners observe idle state).
    pub(super) fn clear_now(&self) {
        if let Some(flag) = &self.flag {
            flag.store(false, Ordering::SeqCst);
        }
    }
}

impl Drop for CompactionRunGuard {
    fn drop(&mut self) {
        if let Some(flag) = &self.flag {
            flag.store(false, Ordering::SeqCst);
        }
        if !self.end_emitted {
            if let Some(events) = &self.events {
                emit_session_event_to(
                    events,
                    SessionEvent::CompactionEnd {
                        reason: self.reason,
                        result: None,
                        aborted: false,
                        will_retry: false,
                        error_message: Some(format!("{} compaction did not complete", self.reason)),
                    },
                );
            }
        }
    }
}

/// Registry-backed stream callback that preserves the full stream lifecycle
/// (upstream dispatches the event stream, not just the final message).
///
/// A `prepare_request`-replaced model takes precedence over the baked model;
/// a replaced thinking level (different from the baked `options.reasoning`)
/// replaces the request's reasoning effort.
pub fn registry_event_stream(
    registry: Arc<ProviderRegistry>,
    model: Model,
    options: StreamOptions,
) -> EventStreamFn {
    let base_thinking = options
        .reasoning
        .unwrap_or(pir_ai_types::ThinkingLevel::Off);
    Box::new(move |request: ProviderRequest| {
        let model = request.model.unwrap_or_else(|| model.clone());
        let mut options = options.clone();
        if request.thinking_level != base_thinking {
            options.reasoning = Some(request.thinking_level);
        }
        // The provider trait takes the context by value; the shared request
        // context is materialized once here (zero-copy when this is the last
        // handle), never deep-cloned at request construction.
        let context = crate::agent::agent_loop::context_into_owned(request.context);
        let stream = registry.stream_resolving_auth(model, context, options);
        Box::pin(async move { stream })
    })
}

// ---------------------------------------------------------------------------
// Event serialization (consumed by the RPC host and embedders)
// ---------------------------------------------------------------------------

/// Serialize one [`AgentEvent`] into its JSON wire shape (used by the RPC
/// mode's `event` lines and available to embedders).
///
/// The `type` strings are the upstream session-event contract
/// (agent-session.ts `_handleAgentEvent` / agent-loop.ts emissions):
/// `StreamStart` → `message_start`, `StreamEvent` → `message_update`,
/// `StreamEnd` → `message_end`, with upstream field names (`message`,
/// `assistantMessageEvent`, `toolCallId`, `toolName`, `isError`,
/// `durationMs`, `parentToolCallId`).
pub fn agent_event_to_json(event: &AgentEvent) -> serde_json::Value {
    use serde_json::json;
    match event {
        // Upstream's agent event is exactly `{ type: "agent_start" }`
        // (`packages/agent/src/types.ts:518`), so the wire carries no context:
        // a session's context can be megabytes, and a consumer that needs it
        // reads the message/request events instead. The structured Rust event
        // keeps the field for in-process listeners.
        AgentEvent::AgentStart { context: _ } => json!({ "type": "agent_start" }),
        AgentEvent::AgentEnd { result } => json!({
            "type": "agent_end",
            "turns": result.turns,
            "aborted": result.aborted,
            "terminal": result.terminal,
            // Upstream carries THIS run's produced messages (the new
            // assistant + tool-result messages), not the full transcript —
            // the extension `agent_end` emit (agent loop) uses the same list.
            "messages": result.new_messages,
            // Upstream `_willRetryAfterAgentEnd` (agent-session.ts:1144,
            // 1200-1214): computed by the loop from the SAME retry counter and
            // structural verdict that drives `auto_retry_*`, never hardcoded.
            "willRetry": result.will_retry,
        }),
        AgentEvent::TurnStart { turn, .. } => json!({
            "type": "turn_start",
            "turn": turn,
        }),
        AgentEvent::TurnEnd {
            turn,
            message,
            tool_results,
        } => json!({
            "type": "turn_end",
            "turn": turn,
            "message": message,
            // Upstream `turn_end.toolResults` (agent-loop.ts:493).
            "toolResults": tool_results,
        }),
        // Non-assistant transcript messages (user/tool-result/custom roles).
        // Assistant messages use `StreamStart`/`StreamEnd`, which serialize as
        // the same upstream `message_start`/`message_end` wire events.
        AgentEvent::MessageStart { turn, message } => json!({
            "type": "message_start",
            "turn": turn,
            "message": message,
        }),
        AgentEvent::MessageEnd { turn, message } => json!({
            "type": "message_end",
            "turn": turn,
            "message": message,
        }),
        AgentEvent::StreamStart { turn, message } => json!({
            "type": "message_start",
            "turn": turn,
            "message": message,
        }),
        AgentEvent::StreamEvent { turn, event } => {
            let partial = crate::agent::agent_loop::assistant_event_partial(event)
                .map(|partial| serde_json::to_value(partial).unwrap_or(serde_json::Value::Null))
                .unwrap_or(serde_json::json!({ "role": "assistant" }));
            json!({
                "type": "message_update",
                "turn": turn,
                "message": partial,
                // The cumulative snapshot rides once, as `message` above. The
                // event's own `partial` is the same message, so serializing
                // the derived event would materialize the whole reply a SECOND
                // time per delta (`to_value(event)` keeps `partial` unless
                // removed by hand); the borrowed wire view forwards every
                // other field, keeping this object byte-identical to the old
                // `to_value(event)` output minus the duplicate `partial`.
                "assistantMessageEvent":
                    crate::coding_agent::json::AssistantMessageEventWire::new(event),
            })
        }
        AgentEvent::StreamEnd { turn, message } => json!({
            "type": "message_end",
            "turn": turn,
            "message": message,
        }),
        AgentEvent::ToolExecutionStart { turn, event, args } => match event {
            crate::agent::tool_batch::ToolExecutionEvent::Start {
                call_id,
                tool_name,
                parent_call_id,
                ..
            } => {
                let mut value = json!({
                    "type": "tool_execution_start",
                    "turn": turn,
                    "toolCallId": call_id,
                    "toolName": tool_name,
                    "args": args,
                });
                if let Some(parent) = parent_call_id {
                    value["parentToolCallId"] = json!(parent);
                }
                value
            }
            crate::agent::tool_batch::ToolExecutionEvent::End { .. } => {
                json!({ "type": "tool_execution_start", "turn": turn, "args": args })
            }
        },
        AgentEvent::ToolExecutionEnd {
            turn,
            event,
            result,
        } => match event {
            crate::agent::tool_batch::ToolExecutionEvent::End {
                call_id,
                tool_name,
                is_error,
                duration_ms,
                parent_call_id,
                ..
            } => {
                let mut value = json!({
                    "type": "tool_execution_end",
                    "turn": turn,
                    "toolCallId": call_id,
                    "toolName": tool_name,
                    "result": result,
                    "isError": is_error,
                });
                if let Some(duration) = duration_ms {
                    value["durationMs"] = json!(duration);
                }
                if let Some(parent) = parent_call_id {
                    value["parentToolCallId"] = json!(parent);
                }
                value
            }
            crate::agent::tool_batch::ToolExecutionEvent::Start { .. } => {
                json!({ "type": "tool_execution_end", "turn": turn, "result": result })
            }
        },
        AgentEvent::ToolExecutionUpdate {
            turn,
            call_id,
            tool_name,
            parent_call_id,
            args,
            partial,
        } => {
            // Upstream `tool_execution_update` shape (agent-loop.ts:792):
            // `parentToolCallId` rides only for nested (tool-issued) calls.
            let mut value = json!({
                "type": "tool_execution_update",
                "turn": turn,
                "toolCallId": call_id,
                "toolName": tool_name,
                "args": args,
                "partialResult": partial,
            });
            if let Some(parent) = parent_call_id {
                value["parentToolCallId"] = json!(parent);
            }
            value
        }
        AgentEvent::Compaction { turn } => json!({
            "type": "compaction",
            "turn": turn,
        }),
    }
}

#[cfg(test)]
mod fanout_tests {
    use super::*;

    /// The RPC host relies on the fan-out contract: subscribers run in
    /// registration order, and a single subscriber receives the event by
    /// move (no deep clone of the payload). The clone count is the seam a
    /// multi-subscriber fan-out must raise by exactly `n - 1`.
    #[test]
    fn session_event_fanout_moves_into_single_subscriber_and_keeps_order() {
        // (1) One subscriber: the moved event reaches it, zero clones.
        reset_session_event_fanout_clones();
        let seen = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let counter = Arc::clone(&seen);
        let single: SessionEventHandler = Arc::new(move |event: SessionEvent| {
            assert!(matches!(
                event,
                SessionEvent::AgentSettled { aborted: true }
            ));
            counter.fetch_add(1, Ordering::SeqCst);
        });
        emit_session_event_to(
            &std::sync::RwLock::new(vec![single]),
            SessionEvent::AgentSettled { aborted: true },
        );
        assert_eq!(seen.load(Ordering::SeqCst), 1, "the handler must run");
        assert_eq!(
            session_event_fanout_clones(),
            0,
            "a single subscriber must take the event by move, never clone it"
        );

        // (2) Three subscribers: registration order, and the last one takes
        // the event by move (exactly `n - 1` clones).
        reset_session_event_fanout_clones();
        let order = Arc::new(std::sync::Mutex::new(Vec::new()));
        let mut handlers: Vec<SessionEventHandler> = Vec::new();
        for index in 0..3usize {
            let order = Arc::clone(&order);
            handlers.push(Arc::new(move |event: SessionEvent| {
                let entry = match event {
                    SessionEvent::EntryAppended { entry } => entry,
                    other => panic!("unexpected event: {other:?}"),
                };
                assert_eq!(entry["id"], "e1");
                order.lock().unwrap().push(index);
            }));
        }
        emit_session_event_to(
            &std::sync::RwLock::new(handlers),
            SessionEvent::EntryAppended {
                entry: serde_json::json!({ "id": "e1", "message": { "role": "user" } }),
            },
        );
        assert_eq!(
            *order.lock().unwrap(),
            vec![0, 1, 2],
            "subscribers must run in registration order"
        );
        assert_eq!(
            session_event_fanout_clones(),
            2,
            "only the handlers before the last pay a clone"
        );
    }
}
