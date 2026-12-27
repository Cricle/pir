use super::*;

// ---------------------------------------------------------------------------
// Extension UI bridge (upstream `RpcExtensionUIRequest` / `RpcExtensionUIResponse`)
// ---------------------------------------------------------------------------

/// Serialize one presentation-class extension notification as an upstream
/// `RpcExtensionUIRequest` wire object (rpc-types.ts:253-297). `None` marks
/// a notification RPC mode does not forward (working message, theme,
/// autocomplete — upstream no-ops these) or an unsupported dialog kind (the
/// caller cancels it fail-safe).
///
/// Divergence note: upstream declares `select` options as `string[]`, but
/// pir's `ctx.ui.select` accepts non-string options and the JS prelude
/// normalizes them to `{value, label}` entries — the wire carries that
/// normalized array so the client can echo the option `value` back.
pub(super) fn extension_ui_request_value(notification: &Notification) -> Option<Value> {
    match notification {
        Notification::DialogRequest {
            id,
            kind,
            title,
            options,
        } => {
            let title = title
                .clone()
                .or_else(|| {
                    options
                        .get("title")
                        .and_then(Value::as_str)
                        .map(str::to_owned)
                })
                .unwrap_or_default();
            match kind.as_str() {
                "select" => Some(json!({
                    "type": "extension_ui_request",
                    "id": id.to_string(),
                    "method": "select",
                    "title": title,
                    "options": options.get("options").cloned().unwrap_or_else(|| json!([])),
                })),
                "confirm" => Some(json!({
                    "type": "extension_ui_request",
                    "id": id.to_string(),
                    "method": "confirm",
                    "title": title,
                    "message": options
                        .get("message")
                        .and_then(Value::as_str)
                        .unwrap_or_default(),
                })),
                "input" => {
                    let mut request = json!({
                        "type": "extension_ui_request",
                        "id": id.to_string(),
                        "method": "input",
                        "title": title,
                    });
                    if let Some(placeholder) = options.get("placeholder").and_then(Value::as_str) {
                        request["placeholder"] = json!(placeholder);
                    }
                    // Protocol parity: upstream echoes the extension's
                    // `opts.timeout` in the request (rpc-mode.ts select/input/
                    // confirm); pir enforces its runtime dialog TTL instead.
                    if let Some(timeout) = options.get("timeout") {
                        request["timeout"] = timeout.clone();
                    }
                    Some(request)
                }
                "editor" => {
                    let mut request = json!({
                        "type": "extension_ui_request",
                        "id": id.to_string(),
                        "method": "editor",
                        "title": title,
                    });
                    if let Some(prefill) = options.get("prefill").and_then(Value::as_str) {
                        request["prefill"] = json!(prefill);
                    }
                    Some(request)
                }
                _ => None,
            }
        }
        Notification::Notify { message, level } => Some(json!({
            "type": "extension_ui_request",
            "id": fire_and_forget_ui_id(),
            "method": "notify",
            "message": message,
            "notifyType": level,
        })),
        Notification::Status { key, text } => Some(json!({
            "type": "extension_ui_request",
            "id": fire_and_forget_ui_id(),
            "method": "setStatus",
            "statusKey": key,
            "statusText": text,
        })),
        Notification::Widget { id, content } => {
            // Upstream forwards only array content (widget lines) or a
            // removal (`undefined`); component factories are unsupported in
            // RPC mode.
            let lines = match content {
                Value::Array(lines) => json!(lines),
                Value::Null => Value::Null,
                _ => return None,
            };
            Some(json!({
                "type": "extension_ui_request",
                "id": fire_and_forget_ui_id(),
                "method": "setWidget",
                "widgetKey": id,
                "widgetLines": lines,
            }))
        }
        Notification::SetTitle(title) => Some(json!({
            "type": "extension_ui_request",
            "id": fire_and_forget_ui_id(),
            "method": "setTitle",
            "title": title,
        })),
        // `pasteToEditor` falls back to `setEditorText` upstream
        // (rpc-mode.ts pasteToEditor).
        Notification::EditorSetText(text) | Notification::EditorPaste(text) => Some(json!({
            "type": "extension_ui_request",
            "id": fire_and_forget_ui_id(),
            "method": "set_editor_text",
            "text": text,
        })),
        // Working message, theme, autocomplete and other TUI-only concerns
        // are no-ops upstream (rpc-mode.ts) and stay unforwarded here.
        _ => None,
    }
}

/// The dialog reply carried by an `extension_ui_response` frame (upstream
/// `{value|confirmed|cancelled}`): a `value` passes through, `confirmed`
/// becomes a boolean, everything else (including `cancelled: true` and a
/// bare ack) resolves `null`. The JS prelude maps `null` to `undefined`
/// (cancelled/absent) for select/input/editor and to a non-boolean (also
/// `undefined`) for confirm — the pir fail-safe answer.
pub(super) fn extension_ui_response_value(response: &Value) -> Value {
    match response.get("value") {
        Some(value) if !value.is_null() => value.clone(),
        _ => match response.get("confirmed") {
            Some(Value::Bool(confirmed)) => Value::Bool(*confirmed),
            _ => Value::Null,
        },
    }
}

/// One extension-UI poll tick: take the presentation-class notifications
/// queued by the attached session's extension runtime and emit them as
/// `extension_ui_request` protocol lines. `Ok(true)` means at least one
/// notification was drained (the poller resets its backoff), `Ok(false)` an
/// empty queue; `Err(())` means the output writer died (the poller must
/// stop).
pub(super) async fn drain_extension_ui_notifications(
    session: &AgentSession,
    out: &Out,
) -> Result<bool, ()> {
    let Some(runtime) = session.extensions_handle() else {
        return Ok(false);
    };
    if runtime.pending_notification_count() == 0 {
        return Ok(false);
    }
    let mut drained = false;
    for notification in runtime.take_notifications(Notification::is_presentation) {
        drained = true;
        match extension_ui_request_value(&notification) {
            Some(request) => {
                if out.send(request).await.is_err() {
                    return Err(());
                }
            }
            None => {
                // An unsupported dialog kind must not leave the JS
                // `ctx.ui` await wedged until the TTL: cancel it
                // immediately (the reply is `null`, the prelude's
                // cancelled/undefined answer). Everything else that is not
                // forwardable is dropped like upstream's RPC no-ops.
                if let Notification::DialogRequest { id, kind, .. } = notification {
                    eprintln!("pir rpc: cancelling unsupported dialog kind: {kind}");
                    runtime.respond_dialog(&id.to_string(), Value::Null);
                }
            }
        }
    }
    Ok(drained)
}
