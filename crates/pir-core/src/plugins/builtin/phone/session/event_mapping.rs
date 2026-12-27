use super::*;

#[doc(hidden)]
pub enum MappedEvent {
    Line(Value),
    Snapshot {
        worker_id: String,
        /// Envelope without `commands`; re-added per client when needed.
        envelope: Value,
        commands: Option<Value>,
    },
}

pub(super) fn server_envelope(event: &str, data: Value) -> Value {
    json!({ "channel": "server", "event": event, "data": data })
}

pub(super) fn rpc_envelope(event: &Value, payload: Value) -> Value {
    let mut envelope = json!({ "channel": "rpc", "payload": payload });
    if let Some(worker_id) = event.get("sessionWorkerId") {
        envelope["sessionWorkerId"] = worker_id.clone();
    }
    envelope
}

pub(super) fn data_or_rest(event: &Value) -> Value {
    event.get("data").cloned().unwrap_or_else(|| {
        let mut object = event.as_object().cloned().unwrap_or_default();
        object.remove("type");
        object.remove("sessionWorkerId");
        Value::Object(object)
    })
}

pub(super) fn normalize_snapshot(event: &Value, config: &BridgeConfig) -> MappedEvent {
    let mut envelope = event.as_object().cloned().unwrap_or_default();
    envelope.remove("type");
    envelope.insert("channel".to_owned(), Value::String("snapshot".to_owned()));

    let worker_id = envelope
        .get("sessionWorkerId")
        .and_then(Value::as_str)
        .map(str::to_owned)
        .unwrap_or_else(|| pir_builtin_phone::PARENT_SESSION_ID.to_owned());
    envelope.insert(
        "sessionWorkerId".to_owned(),
        Value::String(worker_id.clone()),
    );

    let commands = envelope.remove("commands").filter(|value| !value.is_null());
    let present = envelope
        .get("messages")
        .and_then(Value::as_array)
        .map(Vec::len)
        .unwrap_or(0);
    // A host that already windowed its snapshot (the parent's
    // `transcript_json_window`) declares the real total and the truncation
    // flag. The host's window is a protocol constant, while
    // `config.snapshot_message_window` may be larger; re-deriving truncation
    // from the bridge window used to drop both markers for such a host and
    // make the missing history unreachable.
    let declared_total = envelope
        .get("totalMessageCount")
        .and_then(Value::as_u64)
        .and_then(|value| usize::try_from(value).ok());
    let window = config.snapshot_message_window.max(1);

    let host_truncated = declared_total.is_some_and(|total| total > present);
    if host_truncated {
        // Trust the host's total/flag; only enforce the (possibly smaller)
        // bridge window on the array that is present.
        let total = declared_total.unwrap_or(present);
        if present > window {
            if let Some(messages) = envelope.get("messages").and_then(Value::as_array) {
                let start = present - window;
                envelope.insert(
                    "messages".to_owned(),
                    Value::Array(messages[start..].to_vec()),
                );
            }
        }
        envelope.insert("historyTruncated".to_owned(), Value::Bool(true));
        envelope.insert("totalMessageCount".to_owned(), json!(total));
    } else if present > window {
        // Legacy/full-array host (no declaration, or an untruncated total):
        // keep the last `window` messages and report the true total.
        if let Some(messages) = envelope.get("messages").and_then(Value::as_array) {
            let start = present - window;
            envelope.insert(
                "messages".to_owned(),
                Value::Array(messages[start..].to_vec()),
            );
        }
        envelope.insert("historyTruncated".to_owned(), Value::Bool(true));
        envelope.insert("totalMessageCount".to_owned(), json!(present));
    } else {
        envelope.remove("historyTruncated");
        envelope.remove("totalMessageCount");
    }

    MappedEvent::Snapshot {
        worker_id,
        envelope: Value::Object(envelope),
        commands,
    }
}

pub(super) fn normalize_earlier(event: &Value, config: &BridgeConfig) -> Value {
    let mut envelope = event.as_object().cloned().unwrap_or_default();
    envelope.remove("type");
    envelope.insert("channel".to_owned(), Value::String("snapshot".to_owned()));
    envelope.insert(
        "event".to_owned(),
        Value::String("earlier-messages".to_owned()),
    );
    if !envelope.contains_key("sessionWorkerId") {
        envelope.insert(
            "sessionWorkerId".to_owned(),
            Value::String(pir_builtin_phone::PARENT_SESSION_ID.to_owned()),
        );
    }

    let max = config.earlier_page_max.max(1);
    if let Some(messages) = envelope.get("messages").and_then(Value::as_array) {
        if messages.len() > max {
            let skip = messages.len() - max;
            envelope.insert(
                "messages".to_owned(),
                Value::Array(messages[skip..].to_vec()),
            );
            if let Some(start) = envelope.get("startIndex").and_then(Value::as_u64) {
                envelope.insert("startIndex".to_owned(), json!(start + skip as u64));
            }
        }
    }

    Value::Object(envelope)
}

pub(super) fn slim_message_update(event: &Value) -> Value {
    let mut payload = json!({ "type": "message_update" });
    if let Some(message) = event.get("message") {
        if message.get("role").and_then(Value::as_str) == Some("assistant") {
            payload["message"] = json!({
                "role": "assistant",
                "timestamp": message.get("timestamp").cloned().unwrap_or(Value::Null),
            });
        } else {
            payload["message"] = message.clone();
        }
    }
    if let Some(update) = event.get("assistantMessageEvent") {
        payload["assistantMessageEvent"] = update.clone();
    }
    payload
}

pub(super) fn trim_tool_text_parts(value: &mut Value, cap: usize) {
    let Some(content) = value.get_mut("content").and_then(Value::as_array_mut) else {
        return;
    };
    for part in content {
        if part.get("type").and_then(Value::as_str) != Some("text") {
            continue;
        }
        let Some(text) = part.get("text").and_then(Value::as_str) else {
            continue;
        };
        let count = text.chars().count();
        if count <= cap {
            continue;
        }
        let kept: String = text.chars().take(cap).collect();
        let dropped = count - cap;
        part["text"] = Value::String(format!(
            "{kept}\n\n… [truncated {dropped} characters for the phone view]"
        ));
    }
}

pub(super) fn tool_payload(event: &Value, cap: usize) -> Value {
    let mut payload = event.clone();
    for key in ["partialResult", "result"] {
        if let Some(value) = payload.get_mut(key) {
            trim_tool_text_parts(value, cap);
        }
    }
    payload
}

#[doc(hidden)]
pub fn map_host_event(event: &Value, config: &BridgeConfig) -> Option<MappedEvent> {
    if let Some(channel) = event.get("channel").and_then(Value::as_str) {
        return match channel {
            "snapshot" => {
                if event.get("event").and_then(Value::as_str) == Some("earlier-messages") {
                    Some(MappedEvent::Line(normalize_earlier(event, config)))
                } else {
                    Some(normalize_snapshot(event, config))
                }
            }
            "sessions" | "server" | "rpc" => Some(MappedEvent::Line(event.clone())),
            _ => Some(MappedEvent::Line(event.clone())),
        };
    }

    let event_type = event.get("type").and_then(Value::as_str)?;
    let mapped = match event_type {
        "snapshot" => return Some(normalize_snapshot(event, config)),
        "earlier-messages" => {
            return Some(MappedEvent::Line(normalize_earlier(event, config)));
        }
        "status" => Some(server_envelope("status", data_or_rest(event))),
        "catalog" | "sessions" => Some(json!({
            "channel": "sessions",
            "event": "catalog",
            "data": data_or_rest(event),
        })),
        "stderr" => {
            let text = if let Some(text) = event.get("text") {
                text.clone()
            } else if let Some(data) = event.get("data") {
                data.get("text").cloned().unwrap_or_else(|| data.clone())
            } else {
                Value::String(String::new())
            };
            Some(server_envelope("stderr", json!({ "text": text })))
        }
        "reloading" => Some(server_envelope(
            "reloading",
            json!({
                "message": event
                    .get("message")
                    .cloned()
                    .unwrap_or_else(|| Value::String(String::new())),
            }),
        )),
        "agent-exit" | "agent_exit" => {
            let mut data = data_or_rest(event);
            if !data.is_object() {
                data = json!({});
            }
            Some(server_envelope("agent-exit", data))
        }
        "session-spawned" | "session_spawned" => {
            let mut data = data_or_rest(event);
            if let Some(object) = data.as_object_mut() {
                object
                    .entry("message")
                    .or_insert_with(|| Value::String("Opened new parallel session.".to_owned()));
            }
            Some(server_envelope("session-spawned", data))
        }
        "client-error" | "snapshot-error" | "startup-error" | "parse-error" => {
            let mut data = data_or_rest(event);
            if let Some(object) = data.as_object_mut() {
                object.entry("message").or_insert_with(|| {
                    Value::String("The phone bridge reported an error.".to_owned())
                });
            }
            Some(server_envelope(event_type, data))
        }
        "rpc" => Some(rpc_envelope(
            event,
            event.get("payload").cloned().unwrap_or(Value::Null),
        )),
        "message_update" => Some(rpc_envelope(event, slim_message_update(event))),
        "tool_execution_start" => Some(rpc_envelope(event, event.clone())),
        "tool_execution_update" | "tool_execution_end" => Some(rpc_envelope(
            event,
            tool_payload(event, config.tool_text_cap_chars.max(1)),
        )),
        // The remaining pass-through host events are owned by the engine-free
        // crate's one list (`status`, `message_update` and the three
        // `tool_execution_*` names were already handled above with their own
        // shaping). Reading the list instead of restating it keeps a new host
        // event from being silently dropped here.
        name if pir_builtin_phone::PHONE_HOST_EVENT_NAMES.contains(&name) => {
            Some(rpc_envelope(event, event.clone()))
        }
        name if name.starts_with(pir_builtin_phone::PHONE_CUSTOM_EVENT_PREFIX) => {
            Some(rpc_envelope(event, event.clone()))
        }
        _ => None,
    }?;
    Some(MappedEvent::Line(mapped))
}
