use super::*;

/// Answer call `call_id` of run `run_id` (`CodemodeRun.deliver` /
/// `CodemodeTool.execute`'s resolution). The payload is
/// `{ok, value?, undefined?, message?, properties?, durationMs?, clock?}`.
/// Returns `{"ok":true}` or `{"error":"..."}`.
///
/// This is the text entry point (the JS prelude's `codemodeDeliver` passes the
/// payload as JSON text); a host-side caller already holding the parsed value
/// uses [`deliver_extension_result_value`] and skips the text round-trip.
pub fn deliver_extension_result(run_id: u64, call_id: u64, payload_json: &str) -> String {
    let session = extension_runs()
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .get(&run_id)
        .cloned();
    let Some(session) = session else {
        return serde_json::json!({
            "error": format!("codemode run {run_id} is not active"),
        })
        .to_string();
    };
    let payload: JsonValue = match serde_json::from_str(payload_json) {
        Ok(payload) => payload,
        Err(error) => {
            return serde_json::json!({ "error": format!("invalid delivery payload: {error}") })
                .to_string()
        }
    };
    deliver_payload_to_session(&session, call_id, payload)
}

/// [`deliver_extension_result`] with the payload already parsed and owned.
/// The extension sandbox's session-call tier builds its payload as a
/// [`JsonValue`], so handing the value straight over avoids serializing it to
/// text only to parse it back (`to_string` + `from_str`), and the field
/// extraction below moves the strings out instead of re-copying them
/// (`to_owned` / `cloned`). The delivery semantics are identical: the reply is
/// the same `ToolCallReply` built from the same fields, with the same
/// defaults for a missing or mistyped one, and a non-object payload reads as
/// empty (every read misses, exactly as `Value::get` behaves on it).
pub fn deliver_extension_result_value(run_id: u64, call_id: u64, payload: JsonValue) -> String {
    let session = extension_runs()
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .get(&run_id)
        .cloned();
    let Some(session) = session else {
        return serde_json::json!({
            "error": format!("codemode run {run_id} is not active"),
        })
        .to_string();
    };
    deliver_payload_to_session(&session, call_id, payload)
}

/// Build the [`ToolCallReply`] for one delivery and hand it to the waiting
/// call. `value` / `message` / `properties` are removed from the payload map
/// (moved, not borrowed); the two numeric reads are `Copy` and borrow.
pub(in crate::plugins::codemode) fn deliver_payload_to_session(
    session: &SandboxSession,
    call_id: u64,
    payload: JsonValue,
) -> String {
    let mut payload = match payload {
        JsonValue::Object(map) => map,
        _ => serde_json::Map::new(),
    };
    let ok = matches!(payload.remove("ok"), Some(JsonValue::Bool(true)));
    let mut reply = if ok {
        match payload.remove("value") {
            // JS-side tools round-trip through JSON (upstream's payload is
            // `JSON.stringify(value)`), so the value is structured text.
            Some(JsonValue::String(value)) => ToolCallReply::ok(value, true),
            _ => ToolCallReply::ok_undefined(),
        }
    } else {
        let message = match payload.remove("message") {
            Some(JsonValue::String(message)) => message,
            _ => "tool call failed".to_owned(),
        };
        let mut reply = ToolCallReply::failed(message);
        reply.properties = payload.remove("properties").filter(|p| !p.is_null());
        reply
    };
    reply.duration_ms = payload
        .get("durationMs")
        .and_then(JsonValue::as_f64)
        .unwrap_or(0.0)
        .max(0.0) as u64;
    reply.clock = payload.get("clock").and_then(JsonValue::as_f64);
    match session.deliver(call_id, reply) {
        Ok(()) => r#"{"ok":true}"#.to_owned(),
        Err(error) => serde_json::json!({ "error": error }).to_string(),
    }
}

/// Abort one extension sandbox run: the VM's interrupt handler stops the
/// script (upstream `close()` / an aborted signal), pending calls are failed
/// with the standard `aborted` error, and the session is dropped.
pub fn abort_extension_run(run_id: u64) -> String {
    let session = extension_runs()
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .remove(&run_id);
    let Some(session) = session else {
        return serde_json::json!({
            "error": format!("codemode run {run_id} is not active"),
        })
        .to_string();
    };
    session.abort.abort();
    session.finish();
    r#"{"ok":true}"#.to_owned()
}

/// The JS side is gone (its promise chain died): fail the run's pending calls
/// instead of leaving the sandbox thread waiting forever, and reclaim the
/// registry entry so the detached run cannot leak.
pub fn detach_extension_run(run_id: u64) -> String {
    let session = extension_runs()
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .remove(&run_id);
    let Some(session) = session else {
        return serde_json::json!({
            "error": format!("codemode run {run_id} is not active"),
        })
        .to_string();
    };
    session
        .detached
        .store(true, std::sync::atomic::Ordering::SeqCst);
    session.abort.abort();
    session.finish();
    r#"{"ok":true}"#.to_owned()
}

/// Render a JSON value's kind for a validation message.
pub(in crate::plugins::codemode) fn json_kind(value: &JsonValue) -> &'static str {
    match value {
        JsonValue::Null => "null",
        JsonValue::Bool(_) => "a boolean",
        JsonValue::Number(_) => "a number",
        JsonValue::String(_) => "a string",
        JsonValue::Array(_) => "an array",
        JsonValue::Object(_) => "an object",
    }
}
