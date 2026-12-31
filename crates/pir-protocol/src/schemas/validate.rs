//! Wire-format validation helpers and top-level message validation.

use serde_json::Value;

use super::error::SchemaError;
use super::rpc::{parse_rpc_target, parse_session_target};
use super::session::{validate_server_snapshot, validate_session_snapshot};
use super::transcript::validate_transcript_progress;
use super::PROTOCOL_VERSION;

// ---------------------------------------------------------------------------
// Wire-format validation helpers
// ---------------------------------------------------------------------------

/// Validate a value as a valid JSON value usable in protocol fields.
/// Rejects CBOR byte strings (which are not valid JSON values).
fn json_is_value(v: &Value) -> bool {
    match v {
        Value::Null | Value::Bool(_) | Value::String(_) => true,
        Value::Number(_) => true,
        Value::Array(items) => items.iter().all(json_is_value),
        Value::Object(map) => map.values().all(json_is_value),
    }
}

pub(crate) fn require_string<'a>(v: &'a Value, path: &str) -> Result<&'a str, SchemaError> {
    match v {
        Value::String(s) => Ok(s.as_str()),
        _ => Err(SchemaError::new(format!("{path}: expected string"))),
    }
}

pub(crate) fn require_nonempty_string<'a>(
    v: &'a Value,
    path: &str,
) -> Result<&'a str, SchemaError> {
    let s = require_string(v, path)?;
    if s.is_empty() {
        Err(SchemaError::new(format!("{path}: must not be empty")))
    } else {
        Ok(s)
    }
}

pub(crate) fn require_id<'a>(v: &'a Value, path: &str) -> Result<&'a str, SchemaError> {
    require_nonempty_string(v, path)
}

pub(crate) fn require_integer(v: &Value, path: &str) -> Result<i64, SchemaError> {
    match v {
        Value::Number(n) => {
            if let Some(i) = n.as_i64() {
                Ok(i)
            } else {
                Err(SchemaError::new(format!("{path}: expected integer")))
            }
        }
        _ => Err(SchemaError::new(format!("{path}: expected integer"))),
    }
}

pub(crate) fn require_uint(v: &Value, path: &str) -> Result<i64, SchemaError> {
    let i = require_integer(v, path)?;
    if i < 0 {
        Err(SchemaError::new(format!("{path}: must be non-negative")))
    } else {
        Ok(i)
    }
}

pub(crate) fn require_bool(v: &Value, path: &str) -> Result<bool, SchemaError> {
    match v {
        Value::Bool(b) => Ok(*b),
        _ => Err(SchemaError::new(format!("{path}: expected boolean"))),
    }
}

pub(crate) fn require_literal(v: &Value, expected: &str, path: &str) -> Result<(), SchemaError> {
    let s = require_string(v, path)?;
    if s != expected {
        Err(SchemaError::new(format!(
            "{path}: expected \"{expected}\", got \"{s}\""
        )))
    } else {
        Ok(())
    }
}

pub(crate) fn require_string_literal<'a>(
    v: &'a Value,
    literals: &[&str],
    path: &str,
) -> Result<&'a str, SchemaError> {
    let s = require_string(v, path)?;
    if literals.contains(&s) {
        Ok(s)
    } else {
        Err(SchemaError::new(format!(
            "{path}: expected one of {literals:?}, got \"{s}\""
        )))
    }
}

pub(crate) fn require_array<'a>(v: &'a Value, path: &str) -> Result<&'a [Value], SchemaError> {
    match v {
        Value::Array(a) => Ok(a.as_slice()),
        _ => Err(SchemaError::new(format!("{path}: expected array"))),
    }
}

pub(crate) fn require_object<'a>(
    v: &'a Value,
    path: &str,
) -> Result<&'a serde_json::Map<String, Value>, SchemaError> {
    match v {
        Value::Object(o) => Ok(o),
        _ => Err(SchemaError::new(format!("{path}: expected object"))),
    }
}

/// Validate a strict object: reject unknown fields.
pub(crate) fn validate_strict_object(
    obj: &serde_json::Map<String, Value>,
    allowed: &[&str],
    path: &str,
) -> Result<(), SchemaError> {
    for key in obj.keys() {
        if !allowed.contains(&key.as_str()) {
            return Err(SchemaError::new(format!("{path}: unknown field \"{key}\"")));
        }
    }
    Ok(())
}

/// Validate a strict object with optional fields. Returns the validated object.
pub(crate) fn validate_strict<'a>(
    obj: &'a serde_json::Map<String, Value>,
    allowed: &[&str],
    path: &str,
) -> Result<&'a serde_json::Map<String, Value>, SchemaError> {
    validate_strict_object(obj, allowed, path)?;
    Ok(obj)
}

/// Extract a required field from an object.
pub(crate) fn field<'a>(
    obj: &'a serde_json::Map<String, Value>,
    name: &str,
    path: &str,
) -> Result<&'a Value, SchemaError> {
    obj.get(name)
        .ok_or_else(|| SchemaError::new(format!("{path}: missing required field \"{name}\"")))
}

/// Extract an optional field from an object.
///
/// `pub` because the host's client and RPC dispatch reach it through this
/// crate (`pir-core`'s `client::mod` and `server::dispatch`).
pub fn field_opt<'a>(obj: &'a serde_json::Map<String, Value>, name: &str) -> Option<&'a Value> {
    obj.get(name)
}

// ---------------------------------------------------------------------------
// Validation helpers for specific types
// ---------------------------------------------------------------------------

pub(crate) fn validate_json_value(v: &Value, path: &str) -> Result<(), SchemaError> {
    if !json_is_value(v) {
        return Err(SchemaError::new(format!("{path}: invalid JSON value")));
    }
    Ok(())
}

pub(crate) fn validate_model_ref(v: &Value, path: &str) -> Result<(), SchemaError> {
    let obj = require_object(v, path)?;
    validate_strict(obj, &["provider", "id"], path)?;
    require_nonempty_string(field(obj, "provider", path)?, &format!("{path}.provider"))?;
    require_nonempty_string(field(obj, "id", path)?, &format!("{path}.id"))?;
    Ok(())
}

/// Validate a `usage` object (with its nested `cost`).
///
/// The wire shape mirrors the canonical `pir_ai_types::{Usage, Cost}` — see the
/// deprecation note on the same-named structs in [`super::types`]. That crate
/// owns the field set, so this validator deliberately stays a SUPERSET of it:
///
/// - the core counters (`input`, `output`, `cacheRead`, `cacheWrite`,
///   `totalTokens`) are required and non-negative;
/// - the optional counters `cacheWrite1h` (the Anthropic 1h-retention subset of
///   `cacheWrite`) and `reasoning` are type-checked when present;
/// - `cost.totalFromProvider` (optional bool) is type-checked when present;
/// - unknown ADDITIVE fields are tolerated, not rejected. A hand-maintained
///   allowlist is exactly what let the two copies diverge: before this it
///   rejected every payload built from a real `pir_ai_types::AssistantMessage`,
///   whose `calculate_cost` always sets `cost.totalFromProvider` and whose
///   `Usage` carries `cacheWrite1h`. Tolerance keeps the mirrored value type
///   forward-compatible until the copies are unified (`TODO(unify-usage)`),
///   when this validator can delegate to the canonical type instead.
pub(crate) fn validate_usage(v: &Value, path: &str) -> Result<(), SchemaError> {
    let obj = require_object(v, path)?;
    require_uint(field(obj, "input", path)?, &format!("{path}.input"))?;
    require_uint(field(obj, "output", path)?, &format!("{path}.output"))?;
    require_uint(field(obj, "cacheRead", path)?, &format!("{path}.cacheRead"))?;
    require_uint(
        field(obj, "cacheWrite", path)?,
        &format!("{path}.cacheWrite"),
    )?;
    require_uint(
        field(obj, "totalTokens", path)?,
        &format!("{path}.totalTokens"),
    )?;
    if let Some(opt) = field_opt(obj, "cacheWrite1h") {
        require_uint(opt, &format!("{path}.cacheWrite1h"))?;
    }
    if let Some(opt) = field_opt(obj, "reasoning") {
        require_uint(opt, &format!("{path}.reasoning"))?;
    }
    let cost = field(obj, "cost", path)?;
    let cost_obj = require_object(cost, &format!("{path}.cost"))?;
    require_num_nonneg(
        field(cost_obj, "input", &format!("{path}.cost"))?,
        &format!("{path}.cost.input"),
    )?;
    require_num_nonneg(
        field(cost_obj, "output", &format!("{path}.cost"))?,
        &format!("{path}.cost.output"),
    )?;
    require_num_nonneg(
        field(cost_obj, "cacheRead", &format!("{path}.cost"))?,
        &format!("{path}.cost.cacheRead"),
    )?;
    require_num_nonneg(
        field(cost_obj, "cacheWrite", &format!("{path}.cost"))?,
        &format!("{path}.cost.cacheWrite"),
    )?;
    require_num_nonneg(
        field(cost_obj, "total", &format!("{path}.cost"))?,
        &format!("{path}.cost.total"),
    )?;
    if let Some(opt) = field_opt(cost_obj, "totalFromProvider") {
        require_bool(opt, &format!("{path}.cost.totalFromProvider"))?;
    }
    Ok(())
}

pub(crate) fn require_num_nonneg(v: &Value, path: &str) -> Result<(), SchemaError> {
    match v {
        Value::Number(n) => {
            let negative = n.as_f64().is_some_and(|f| f < 0.0) || n.as_i64().is_some_and(|i| i < 0);
            if negative {
                Err(SchemaError::new(format!("{path}: must be non-negative")))
            } else {
                Ok(())
            }
        }
        _ => Err(SchemaError::new(format!("{path}: expected number"))),
    }
}

/// The single protocol-version rule, shared by BOTH hello directions and by
/// the typed hello builders (`ClientHello::current` / `ClientHello::new`).
///
/// The supported range is exactly [`PROTOCOL_VERSION`]: the wire this crate
/// speaks has one version, so a hello carrying any other value is rejected
/// with the same error on send and on receipt. Previously only the server
/// direction enforced this, so a typed client encoder could emit (and a
/// foreign client could send) a v9 hello the client channel accepted as v8.
/// Returns the checked version.
pub(crate) fn check_protocol_version(version: i64, path: &str) -> Result<i64, SchemaError> {
    if version != PROTOCOL_VERSION {
        return Err(SchemaError::new(format!(
            "{path}: expected {PROTOCOL_VERSION}, got {version}"
        )));
    }
    Ok(version)
}

/// [`check_protocol_version`] over a JSON value: an integer that must equal
/// [`PROTOCOL_VERSION`]. A non-integer, a negative value and a foreign version
/// all fail (the first two with the pre-existing messages).
pub(crate) fn require_protocol_version(v: &Value, path: &str) -> Result<i64, SchemaError> {
    let version = require_uint(v, path)?;
    check_protocol_version(version, path)
}

// ---------------------------------------------------------------------------
// Protocol error
// ---------------------------------------------------------------------------

fn validate_protocol_error(v: &Value, path: &str) -> Result<(), SchemaError> {
    let obj = require_object(v, path)?;
    // Upstream `ProtocolErrorSchema` is a StrictObject of `code` (IdSchema:
    // any non-empty string) and `message`; `details` is not part of the wire
    // schema and is rejected.
    validate_strict(obj, &["code", "message"], path)?;
    require_nonempty_string(field(obj, "code", path)?, &format!("{path}.code"))?;
    require_string(field(obj, "message", path)?, &format!("{path}.message"))?;
    Ok(())
}

// ---------------------------------------------------------------------------
// Commands
// ---------------------------------------------------------------------------

fn validate_command(v: &Value, path: &str) -> Result<(), SchemaError> {
    let obj = require_object(v, path)?;
    let cmd = require_string(field(obj, "command", path)?, &format!("{path}.command"))?;
    match cmd {
        "list" => {
            validate_strict(obj, &["command"], path)?;
        }
        "create" => {
            validate_strict(
                obj,
                &["command", "cwd", "name", "model", "thinkingLevel"],
                path,
            )?;
            if let Some(opt) = field_opt(obj, "cwd") {
                require_nonempty_string(opt, &format!("{path}.cwd"))?;
            }
            if let Some(opt) = field_opt(obj, "name") {
                require_string(opt, &format!("{path}.name"))?;
            }
            if let Some(opt) = field_opt(obj, "model") {
                validate_model_ref(opt, &format!("{path}.model"))?;
            }
            if let Some(opt) = field_opt(obj, "thinkingLevel") {
                require_string_literal(
                    opt,
                    &["off", "minimal", "low", "medium", "high", "xhigh", "max"],
                    &format!("{path}.thinkingLevel"),
                )?;
            }
        }
        "attach" => {
            validate_strict(obj, &["command", "sessionId"], path)?;
            require_id(field(obj, "sessionId", path)?, &format!("{path}.sessionId"))?;
        }
        "detach" => {
            validate_strict(obj, &["command", "sessionId"], path)?;
            require_id(field(obj, "sessionId", path)?, &format!("{path}.sessionId"))?;
        }
        "prompt" => {
            validate_strict(obj, &["command", "sessionId", "text"], path)?;
            require_id(field(obj, "sessionId", path)?, &format!("{path}.sessionId"))?;
            require_string(field(obj, "text", path)?, &format!("{path}.text"))?;
        }
        "steer" => {
            validate_strict(obj, &["command", "sessionId", "text"], path)?;
            require_id(field(obj, "sessionId", path)?, &format!("{path}.sessionId"))?;
            require_string(field(obj, "text", path)?, &format!("{path}.text"))?;
        }
        "abort" => {
            validate_strict(obj, &["command", "sessionId"], path)?;
            require_id(field(obj, "sessionId", path)?, &format!("{path}.sessionId"))?;
        }
        "set_model" => {
            validate_strict(obj, &["command", "sessionId", "model"], path)?;
            require_id(field(obj, "sessionId", path)?, &format!("{path}.sessionId"))?;
            validate_model_ref(field(obj, "model", path)?, &format!("{path}.model"))?;
        }
        "set_thinking" => {
            validate_strict(obj, &["command", "sessionId", "thinkingLevel"], path)?;
            require_id(field(obj, "sessionId", path)?, &format!("{path}.sessionId"))?;
            require_string_literal(
                field(obj, "thinkingLevel", path)?,
                &["off", "minimal", "low", "medium", "high", "xhigh", "max"],
                &format!("{path}.thinkingLevel"),
            )?;
        }
        _ => {
            return Err(SchemaError::new(format!(
                "{path}.command: unknown command \"{cmd}\""
            )))
        }
    }
    Ok(())
}

fn validate_server_event(v: &Value, path: &str) -> Result<(), SchemaError> {
    let obj = require_object(v, path)?;
    let t = require_string(field(obj, "type", path)?, &format!("{path}.type"))?;
    match t {
        "server_snapshot" => {
            validate_strict(obj, &["type", "snapshot"], path)?;
            validate_server_snapshot(field(obj, "snapshot", path)?, &format!("{path}.snapshot"))?;
        }
        "session_snapshot" => {
            validate_strict(obj, &["type", "snapshot"], path)?;
            validate_session_snapshot(field(obj, "snapshot", path)?, &format!("{path}.snapshot"))?;
        }
        "session_progress" => {
            validate_strict(obj, &["type", "sessionId", "progress"], path)?;
            require_id(field(obj, "sessionId", path)?, &format!("{path}.sessionId"))?;
            validate_transcript_progress(field(obj, "progress", path)?, &format!("{path}.progress"))?;
        }
        "session_removed" => {
            validate_strict(obj, &["type", "sessionId"], path)?;
            require_id(field(obj, "sessionId", path)?, &format!("{path}.sessionId"))?;
        }
        _ => return Err(SchemaError::new(format!("{path}.type: expected server_snapshot/session_snapshot/session_progress/session_removed"))),
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// Top-level message validation
// ---------------------------------------------------------------------------

/// Validate a client message value against the protocol v8 schema.
///
/// The v8 envelope (`hello` / `request {id, target, call}` / `cancel`) is the
/// live protocol; the concrete v1 `request {id, request}` shape is still
/// accepted for the stdio RPC transition. A `hello` must carry exactly
/// [`PROTOCOL_VERSION`] (the same rule `parse_server_message` applies), so a
/// foreign version is rejected here instead of being accepted as ours.
pub fn parse_client_message(value: &Value) -> Result<(), SchemaError> {
    let obj = require_object(value, "")?;
    let t = require_string(field(obj, "type", "")?, ".type")?;
    match t {
        "hello" => {
            validate_strict(obj, &["type", "version"], "")?;
            // Same rule as the server direction (`parse_server_message`): the
            // supported range is exactly `PROTOCOL_VERSION`, so a foreign
            // client version is not silently accepted as ours.
            require_protocol_version(field(obj, "version", "")?, ".version")?;
            Ok(())
        }
        "request" => {
            if obj.contains_key("target") {
                // v8 generic RPC envelope.
                validate_strict(obj, &["type", "id", "target", "call"], "")?;
                require_id(field(obj, "id", "")?, ".id")?;
                parse_rpc_target(field(obj, "target", "")?, ".target")?;
                validate_json_value(field(obj, "call", "")?, ".call")?;
                Ok(())
            } else {
                // Legacy concrete request catalog.
                validate_strict(obj, &["type", "id", "request"], "")?;
                require_id(field(obj, "id", "")?, ".id")?;
                validate_command(field(obj, "request", "")?, ".request")?;
                Ok(())
            }
        }
        "cancel" => {
            validate_strict(obj, &["type", "id", "target"], "")?;
            require_id(field(obj, "id", "")?, ".id")?;
            parse_rpc_target(field(obj, "target", "")?, ".target")?;
            Ok(())
        }
        _ => Err(SchemaError::new(
            "client message: expected type \"hello\", \"request\", or \"cancel\"",
        )),
    }
}

/// Validate a server message value against the protocol v8 schema.
///
/// The v8 envelope (`hello {version, serverId}` / `hello_error` /
/// `response` / `service_update` / `attachment`) is the live protocol; the
/// concrete v1 shapes (`hello {connectionId, snapshot}`, `event`, command
/// results) are still accepted for the stdio RPC transition.
pub fn parse_server_message(value: &Value) -> Result<(), SchemaError> {
    let obj = require_object(value, "")?;
    let t = require_string(field(obj, "type", "")?, ".type")?;
    match t {
        "hello" => {
            if obj.contains_key("serverId") {
                // v8 server hello.
                validate_strict(obj, &["type", "version", "serverId"], "")?;
                require_protocol_version(field(obj, "version", "")?, ".version")?;
                require_id(field(obj, "serverId", "")?, ".serverId")?;
                Ok(())
            } else {
                // Legacy server hello (stdio RPC transition).
                validate_strict(obj, &["type", "version", "connectionId", "snapshot"], "")?;
                require_protocol_version(field(obj, "version", "")?, ".version")?;
                require_id(field(obj, "connectionId", "")?, ".connectionId")?;
                validate_server_snapshot(field(obj, "snapshot", "")?, ".snapshot")?;
                Ok(())
            }
        }
        "hello_error" => {
            validate_strict(obj, &["type", "error"], "")?;
            validate_protocol_error(field(obj, "error", "")?, ".error")?;
            Ok(())
        }
        "response" => {
            // v8 response envelope; the legacy command-result `result` values
            // are opaque JSON values and therefore accepted unchanged.
            validate_strict(obj, &["type", "id", "ok", "result", "error"], "")?;
            require_id(field(obj, "id", "")?, ".id")?;
            let ok = require_bool(field(obj, "ok", "")?, ".ok")?;
            if ok {
                if field_opt(obj, "error").is_some() {
                    return Err(SchemaError::new(
                        ".response: ok=true must not have error field",
                    ));
                }
                if let Some(result) = field_opt(obj, "result") {
                    validate_json_value(result, ".result")?;
                }
            } else {
                if field_opt(obj, "result").is_some() {
                    return Err(SchemaError::new(
                        ".response: ok=false must not have result field",
                    ));
                }
                validate_protocol_error(field(obj, "error", "")?, ".error")?;
            }
            Ok(())
        }
        "service_update" => {
            validate_strict(obj, &["type", "subscriptionId", "update"], "")?;
            require_id(field(obj, "subscriptionId", "")?, ".subscriptionId")?;
            validate_json_value(field(obj, "update", "")?, ".update")?;
            Ok(())
        }
        "attachment" => {
            validate_strict(obj, &["type", "attachment"], "")?;
            let attachment = field(obj, "attachment", "")?;
            if !attachment.is_null() {
                parse_session_target(attachment, ".attachment")?;
            }
            Ok(())
        }
        "event" => {
            validate_strict(obj, &["type", "event"], "")?;
            validate_server_event(field(obj, "event", "")?, ".event")?;
            Ok(())
        }
        _ => Err(SchemaError::new(
            "server message: expected type \"hello\"/\"hello_error\"/\"response\"/\"service_update\"/\"attachment\"",
        )),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    /// A `usage` object exactly as `pir_ai_types::Usage` serializes one: the
    /// optional Anthropic 1h cache counter and the `totalFromProvider` cost
    /// flag that `calculate_cost` always sets are present.
    fn usage_with_ai_types_fields() -> Value {
        json!({
            "input": 10,
            "output": 20,
            "cacheRead": 30,
            "cacheWrite": 40,
            "cacheWrite1h": 5,
            "reasoning": 3,
            "totalTokens": 100,
            "cost": {
                "input": 0.001,
                "output": 0.002,
                "cacheRead": 0.0005,
                "cacheWrite": 0.0004,
                "total": 0.0039,
                "totalFromProvider": false
            }
        })
    }

    /// P1 regression: the strict allowlist used to reject `cacheWrite1h` and
    /// `cost.totalFromProvider`, so a payload built from a real
    /// `pir_ai_types::AssistantMessage` failed validation.
    #[test]
    fn validate_usage_accepts_the_ai_types_field_set() {
        validate_usage(&usage_with_ai_types_fields(), "usage")
            .expect("usage carrying cacheWrite1h/totalFromProvider must be accepted");
    }

    /// The canonical producer owns the field set, so additive counters and
    /// flags are tolerated (the strict allowlist is what let the copies
    /// diverge); the required core counters are still enforced.
    #[test]
    fn validate_usage_tolerates_additive_fields() {
        let mut usage = usage_with_ai_types_fields();
        usage
            .as_object_mut()
            .expect("usage object")
            .insert("cacheWrite5m".into(), json!(1));
        validate_usage(&usage, "usage").expect("additive usage field tolerated");
    }

    #[test]
    fn validate_usage_still_rejects_a_missing_core_or_a_bad_optional() {
        let mut missing = usage_with_ai_types_fields();
        missing
            .as_object_mut()
            .expect("usage object")
            .remove("cacheWrite");
        assert!(
            validate_usage(&missing, "usage").is_err(),
            "a missing core counter is still an error"
        );

        let mut bad_flag = usage_with_ai_types_fields();
        bad_flag["cost"]["totalFromProvider"] = json!("yes");
        assert!(
            validate_usage(&bad_flag, "usage").is_err(),
            "totalFromProvider must be a boolean"
        );

        let mut bad_1h = usage_with_ai_types_fields();
        bad_1h["cacheWrite1h"] = json!(-1);
        assert!(
            validate_usage(&bad_1h, "usage").is_err(),
            "cacheWrite1h must be a non-negative integer"
        );
    }

    /// End-to-end: the wire payload a host builds from a real assistant
    /// message must pass the public snapshot validator.
    #[test]
    fn session_snapshot_with_ai_types_usage_is_accepted() {
        let snapshot = json!({
            "id": "s1",
            "cwd": "C:/work",
            "createdAt": 1,
            "updatedAt": 2,
            "phase": "idle",
            "model": {"provider": "gjl", "id": "deepseek-v4.1-flash-1017"},
            "thinkingLevel": "off",
            "attached": true,
            "locked": false,
            "revision": 0,
            "transcript": [{
                "id": "m1",
                "role": "assistant",
                "content": [{"type": "text", "text": "hi"}],
                "model": {"provider": "gjl", "id": "deepseek-v4.1-flash-1017"},
                "usage": usage_with_ai_types_fields(),
                "status": "complete",
                "stopReason": "stop",
                "timestamp": 3
            }],
            "queuedSteer": [],
            "queuedSteerCount": 0
        });
        validate_session_snapshot(&snapshot, "snapshot")
            .expect("snapshot with ai-types usage must be accepted");
    }

    /// P2 regression: the client channel used to accept ANY non-negative
    /// `hello.version` (only `parse_server_message` compared it to
    /// `PROTOCOL_VERSION`), so a v9 client was accepted as v8.
    #[test]
    fn client_hello_enforces_the_supported_version() {
        // Supported version passes.
        parse_client_message(&json!({ "type": "hello", "version": PROTOCOL_VERSION }))
            .expect("the supported version is accepted");

        // Every version outside the supported range is rejected with the same
        // rule (and message) the server direction uses.
        for version in [
            0,
            1,
            PROTOCOL_VERSION - 1,
            PROTOCOL_VERSION + 1,
            9,
            99,
            i64::MAX,
        ] {
            if version == PROTOCOL_VERSION {
                continue;
            }
            let error = parse_client_message(&json!({ "type": "hello", "version": version }))
                .expect_err("a foreign version must be rejected client-side");
            assert!(
                error
                    .to_string()
                    .contains(&format!("expected {PROTOCOL_VERSION}, got {version}")),
                "unexpected error for version {version}: {error}"
            );
        }

        // Non-integer and negative values keep their pre-existing errors.
        assert!(parse_client_message(&json!({ "type": "hello", "version": "8" })).is_err());
        assert!(parse_client_message(&json!({ "type": "hello", "version": 8.5 })).is_err());
        assert!(parse_client_message(&json!({ "type": "hello", "version": -1 })).is_err());
    }

    /// The server direction keeps the identical rule through the shared helper
    /// (v8 hello and legacy hello).
    #[test]
    fn server_hello_uses_the_same_version_rule() {
        let server_id = "0f8fad5b-d9cb-469f-a165-70867728950e";
        parse_server_message(
            &json!({ "type": "hello", "version": PROTOCOL_VERSION, "serverId": server_id }),
        )
        .expect("the supported version is accepted");
        let error = parse_server_message(
            &json!({ "type": "hello", "version": PROTOCOL_VERSION + 1, "serverId": server_id }),
        )
        .expect_err("a foreign server version is rejected");
        assert!(
            error
                .to_string()
                .contains(&format!("expected {PROTOCOL_VERSION}")),
            "unexpected error: {error}"
        );
    }
}
