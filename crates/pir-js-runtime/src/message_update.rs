//! `message_update` payload construction.
//!
//! The reference (`message_update_payload`) and compact
//! (`native_message_update_payload`) wire builders, moved out of the agent
//! loop: they are pure serializers over `pir_ai_types::AssistantMessageEvent`
//! with no agent state. `pir-core`'s agent loop re-exports them, and this
//! crate's `runtime::dispatch` is the other consumer.
//!
//! [`AssistantMessageEventWire`] is the borrowed view that never visits the
//! cumulative `partial`: the per-delta cost stays O(delta) instead of
//! serializing (and dropping) the whole accumulated reply on every event.

use pir_ai_types::{AssistantMessage, AssistantMessageEvent, ContentBlock, ThinkingLevel};
use serde_json::Value as JsonValue;

pub fn message_update_payload(event: &AssistantMessageEvent) -> JsonValue {
    assistant_event_payload(event, true)
}

/// The compact `message_update` payload for the NATIVE (Rust) plugin fan-out.
///
/// Native handlers receive a `serde_json::Value` they own, and the reference
/// construction materializes the cumulative reply twice per delta (the event
/// tree plus the hoisted `message`) — O(reply) per delta, O(reply²) per reply,
/// the same shape the JS face used to pay. This construction keeps the
/// reference KEYS (`type`, `message`, `assistantMessageEvent`) and the
/// reference values for the O(1) scalar part of the message, but drops the
/// message's `content`: the per-delta event already carries the delta, and a
/// native consumer that wants the full text reads `message_end`, exactly like
/// the documented JS picture (`prelude.js.txt`: the live message is rebuilt
/// from deltas there too). Delivered payloads stay O(delta).
pub fn native_message_update_payload(event: &AssistantMessageEvent) -> JsonValue {
    assistant_event_payload(event, false)
}

/// Shared construction behind [`message_update_payload`] and
/// [`native_message_update_payload`]: `with_content` selects whether the
/// hoisted `message` carries the cumulative `content` (reference) or omits it
/// (compact).
fn assistant_event_payload(event: &AssistantMessageEvent, with_content: bool) -> JsonValue {
    if !with_content {
        // Compact route: never materialize the cumulative snapshot. The event
        // view forwards only the event's own fields (O(delta)) and the message
        // view carries the O(1) scalars. One combined serializer builds the
        // payload value directly; the previous form materialized the event and
        // message subtrees as separate `Value`s and then copied both into a
        // third map (three trees per delta instead of one).
        return serde_json::to_value(NativeMessageUpdateWire { event })
            .unwrap_or_else(|_| serde_json::json!({ "type": "message_update" }));
    }
    let assistant_event = match serde_json::to_value(event) {
        Ok(value) => value,
        Err(_) => JsonValue::Null,
    };
    let message_json = assistant_event
        .get("partial")
        .filter(|partial| partial.is_object())
        .cloned()
        .unwrap_or_else(|| serde_json::json!({ "role": "assistant" }));
    let mut payload = serde_json::Map::new();
    payload.insert(
        "type".to_string(),
        JsonValue::String("message_update".to_string()),
    );
    payload.insert("message".to_string(), message_json);
    payload.insert("assistantMessageEvent".to_string(), assistant_event);
    JsonValue::Object(payload)
}

/// Single-pass compact `message_update` payload serializer: the exact
/// `{type, message, assistantMessageEvent}` object the compact route used to
/// assemble from two intermediate `serde_json::Value` trees. Serializing the
/// combined view straight into the target `Value` removes those intermediate
/// maps/arrays from every native per-delta dispatch (the message and event
/// subtrees are still built, but exactly once, in their final place).
struct NativeMessageUpdateWire<'a> {
    event: &'a AssistantMessageEvent,
}

impl serde::Serialize for NativeMessageUpdateWire<'_> {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        use serde::ser::SerializeMap;
        let mut map = serializer.serialize_map(Some(3))?;
        map.serialize_entry("type", "message_update")?;
        match assistant_event_partial(self.event) {
            Some(partial) => {
                map.serialize_entry("message", &NativePartialMessageWire::new(partial))?;
            }
            None => {
                map.serialize_entry("message", &RoleOnlyMessageWire { role: "assistant" })?;
            }
        }
        map.serialize_entry(
            "assistantMessageEvent",
            &AssistantMessageEventWire::new(self.event),
        )?;
        map.end()
    }
}

/// The `{"role": "assistant"}` fallback slot of the compact wire.
#[derive(serde::Serialize)]
struct RoleOnlyMessageWire {
    role: &'static str,
}

/// The O(1) scalar view of a partial assistant message for the compact native
/// wire: every field EXCEPT the cumulative `content` (and the potentially
/// large `diagnostics`/`deferred` payloads), with the reference serde names.
/// Drift guard: `native_message_update_message_matches_reference_minus_content`
/// (tests/) compares it against the reference message on every stream shape.
#[derive(serde::Serialize)]
struct NativePartialMessageWire<'a> {
    role: &'a pir_ai_types::AssistantRole,
    api: &'a pir_ai_types::ApiId,
    provider: &'a pir_ai_types::ProviderId,
    model: &'a str,
    #[serde(rename = "responseModel", skip_serializing_if = "Option::is_none")]
    response_model: Option<&'a str>,
    #[serde(rename = "responseId", skip_serializing_if = "Option::is_none")]
    response_id: Option<&'a str>,
    usage: &'a pir_ai_types::Usage,
    #[serde(rename = "stopReason")]
    stop_reason: pir_ai_types::StopReason,
    #[serde(rename = "errorMessage", skip_serializing_if = "Option::is_none")]
    error_message: Option<&'a str>,
    #[serde(rename = "rawStopReason", skip_serializing_if = "Option::is_none")]
    raw_stop_reason: Option<&'a str>,
    #[serde(rename = "endTurn", skip_serializing_if = "Option::is_none")]
    end_turn: Option<bool>,
    #[serde(
        rename = "providerThinkingLevel",
        skip_serializing_if = "Option::is_none"
    )]
    provider_thinking_level: Option<&'a str>,
    #[serde(rename = "thinkingLevel", skip_serializing_if = "Option::is_none")]
    thinking_level: Option<&'a ThinkingLevel>,
    #[serde(rename = "durationMs", skip_serializing_if = "Option::is_none")]
    duration_ms: Option<u64>,
    timestamp: u64,
}

impl<'a> NativePartialMessageWire<'a> {
    fn new(partial: &'a AssistantMessage) -> Self {
        Self {
            role: &partial.role,
            api: &partial.api,
            provider: &partial.provider,
            model: partial.model.as_str(),
            response_model: partial.response_model.as_deref(),
            response_id: partial.response_id.as_deref(),
            usage: &partial.usage,
            stop_reason: partial.stop_reason,
            error_message: partial.error_message.as_deref(),
            raw_stop_reason: partial.raw_stop_reason.as_deref(),
            end_turn: partial.end_turn,
            provider_thinking_level: partial.provider_thinking_level.as_deref(),
            thinking_level: partial.thinking_level.as_ref(),
            duration_ms: partial.duration_ms,
            timestamp: partial.timestamp,
        }
    }
}

pub struct AssistantMessageEventWire<'a> {
    event: &'a AssistantMessageEvent,
}

impl<'a> AssistantMessageEventWire<'a> {
    pub fn new(event: &'a AssistantMessageEvent) -> Self {
        Self { event }
    }
}

impl serde::Serialize for AssistantMessageEventWire<'_> {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        use serde::ser::SerializeMap;
        match self.event {
            AssistantMessageEvent::Start { .. } => {
                let mut map = serializer.serialize_map(Some(1))?;
                map.serialize_entry("type", "start")?;
                map.end()
            }
            AssistantMessageEvent::TextStart { content_index, .. } => {
                let mut map = serializer.serialize_map(Some(2))?;
                map.serialize_entry("type", "text_start")?;
                map.serialize_entry("contentIndex", content_index)?;
                map.end()
            }
            AssistantMessageEvent::TextDelta {
                content_index,
                delta,
                ..
            } => {
                let mut map = serializer.serialize_map(Some(3))?;
                map.serialize_entry("type", "text_delta")?;
                map.serialize_entry("contentIndex", content_index)?;
                map.serialize_entry("delta", delta)?;
                map.end()
            }
            AssistantMessageEvent::TextEnd {
                content_index,
                content,
                ..
            } => {
                let mut map = serializer.serialize_map(Some(3))?;
                map.serialize_entry("type", "text_end")?;
                map.serialize_entry("contentIndex", content_index)?;
                map.serialize_entry("content", content)?;
                map.end()
            }
            AssistantMessageEvent::ThinkingStart { content_index, .. } => {
                let mut map = serializer.serialize_map(Some(2))?;
                map.serialize_entry("type", "thinking_start")?;
                map.serialize_entry("contentIndex", content_index)?;
                map.end()
            }
            AssistantMessageEvent::ThinkingDelta {
                content_index,
                delta,
                ..
            } => {
                let mut map = serializer.serialize_map(Some(3))?;
                map.serialize_entry("type", "thinking_delta")?;
                map.serialize_entry("contentIndex", content_index)?;
                map.serialize_entry("delta", delta)?;
                map.end()
            }
            AssistantMessageEvent::ThinkingEnd {
                content_index,
                content,
                ..
            } => {
                let mut map = serializer.serialize_map(Some(3))?;
                map.serialize_entry("type", "thinking_end")?;
                map.serialize_entry("contentIndex", content_index)?;
                map.serialize_entry("content", content)?;
                map.end()
            }
            AssistantMessageEvent::ToolCallStart {
                content_index,
                partial,
            } => {
                let identity = match partial.content.get(*content_index) {
                    Some(ContentBlock::ToolCall(tool_call)) => Some(tool_call),
                    _ => None,
                };
                let mut map =
                    serializer.serialize_map(Some(if identity.is_some() { 4 } else { 2 }))?;
                map.serialize_entry("type", "toolcall_start")?;
                map.serialize_entry("contentIndex", content_index)?;
                if let Some(tool_call) = identity {
                    map.serialize_entry("id", &tool_call.id)?;
                    map.serialize_entry("toolName", &tool_call.name)?;
                }
                map.end()
            }
            AssistantMessageEvent::ToolCallDelta {
                content_index,
                delta,
                ..
            } => {
                let mut map = serializer.serialize_map(Some(3))?;
                map.serialize_entry("type", "toolcall_delta")?;
                map.serialize_entry("contentIndex", content_index)?;
                map.serialize_entry("delta", delta)?;
                map.end()
            }
            AssistantMessageEvent::ToolCallEnd {
                content_index,
                tool_call,
                ..
            } => {
                let mut map = serializer.serialize_map(Some(3))?;
                map.serialize_entry("type", "toolcall_end")?;
                map.serialize_entry("contentIndex", content_index)?;
                map.serialize_entry("toolCall", tool_call)?;
                map.end()
            }
            AssistantMessageEvent::Done { reason, message } => {
                let mut map = serializer.serialize_map(Some(3))?;
                map.serialize_entry("type", "done")?;
                map.serialize_entry("reason", reason)?;
                map.serialize_entry("message", message)?;
                map.end()
            }
            AssistantMessageEvent::Error { reason, error } => {
                let mut map = serializer.serialize_map(Some(3))?;
                map.serialize_entry("type", "error")?;
                map.serialize_entry("reason", reason)?;
                map.serialize_entry("error", error)?;
                map.end()
            }
        }
    }
}

/// The in-flight assistant message carried by a provider stream event
/// (upstream `event.partial`); `None` for terminal events whose message the
/// caller finalizes separately.
pub fn assistant_event_partial(event: &AssistantMessageEvent) -> Option<&AssistantMessage> {
    match event {
        AssistantMessageEvent::Start { partial }
        | AssistantMessageEvent::TextStart { partial, .. }
        | AssistantMessageEvent::TextDelta { partial, .. }
        | AssistantMessageEvent::TextEnd { partial, .. }
        | AssistantMessageEvent::ThinkingStart { partial, .. }
        | AssistantMessageEvent::ThinkingDelta { partial, .. }
        | AssistantMessageEvent::ThinkingEnd { partial, .. }
        | AssistantMessageEvent::ToolCallStart { partial, .. }
        | AssistantMessageEvent::ToolCallDelta { partial, .. }
        | AssistantMessageEvent::ToolCallEnd { partial, .. } => Some(&**partial),
        AssistantMessageEvent::Done { .. } | AssistantMessageEvent::Error { .. } => None,
    }
}
