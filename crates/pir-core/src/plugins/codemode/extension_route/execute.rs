use super::*;

/// Run one call through the host session's nested-call executor on the
/// agent-loop runtime — the BUILTIN `codemode` tool's path, whose tool calls
/// execute on the agent loop (a multi-task runtime the sandbox thread can
/// spawn onto). The extension sandbox route does not use this: it answers
/// through the JS side ([`session_call_payload`]).
pub(in crate::plugins::codemode) async fn execute_via_session(
    executor: Arc<NestedToolExecutor>,
    loop_handle: tokio::runtime::Handle,
    target: ScriptTarget,
    name: String,
    args_json: String,
    calls: Arc<StdMutex<Vec<ScriptCallRecord>>>,
) -> ToolCallReply {
    let started = Instant::now();
    let record_index = if target == ScriptTarget::Tool {
        let mut records = calls
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        records.push(ScriptCallRecord {
            name: name.clone(),
            status: "cancelled".to_owned(),
            duration_ms: 0,
        });
        Some(records.len() - 1)
    } else {
        None
    };
    let args: JsonValue = serde_json::from_str(&args_json).unwrap_or(JsonValue::Null);
    // Nested execution belongs to the agent-loop runtime (the shared
    // scheduler/queue live there); spawn onto it and await from here.
    let executed = loop_handle.spawn(async move { executor.execute(&name, args).await });
    match executed.await {
        Ok(outcome) => {
            if let Some(index) = record_index {
                let mut records = calls
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                if let Some(record) = records.get_mut(index) {
                    record.status = if outcome.is_error { "error" } else { "ok" }.to_owned();
                    record.duration_ms = started.elapsed().as_millis() as u64;
                }
            }
            if outcome.is_error {
                ToolCallReply::failed(outcome.result.content)
            } else if outcome.result.structured_content.is_some() {
                let value =
                    serde_json::to_string(&outcome.result.structured_content.unwrap_or_default())
                        .unwrap_or_default();
                ToolCallReply::ok(value, true)
            } else {
                ToolCallReply::ok(outcome.result.content, false)
            }
        }
        Err(join_error) => ToolCallReply::failed(format!("tool execution failed: {join_error}")),
    }
}

/// Run one session-tier call and build the `codemodeDeliver` payload the JS
/// side answers with (`__pir_host.codemodeSessionCall`).
///
/// This is the builtin `codemode` tool's call path — the host session's
/// nested-call executor — awaited INSIDE the host function's own future: the
/// nested pipeline must run in the extension runtime's task context (the
/// `ctx.executeTool` path), so its `tool_call`/`tool_result` event dispatch can
/// interleave with the script's suspended await. Spawning it onto the runtime
/// from the sandbox thread starved that dispatch (a 30 s event timeout before
/// the call proceeded).
///
/// `Ok` values ride as their strict JSON text (the delivery contract): a text
/// result becomes a JSON string, a structured result its JSON object.
pub async fn session_call_payload(
    executor: Arc<NestedToolExecutor>,
    name: String,
    args_json: String,
) -> JsonValue {
    let started = Instant::now();
    let args: JsonValue = serde_json::from_str(&args_json).unwrap_or(JsonValue::Null);
    let outcome = executor.execute(&name, args).await;
    let duration_ms = started.elapsed().as_millis() as u64;
    if outcome.is_error {
        return serde_json::json!({
            "ok": false,
            "message": outcome.result.content,
            "durationMs": duration_ms,
        });
    }
    let value = match outcome.result.structured_content {
        Some(structured) => serde_json::to_string(&structured).unwrap_or_default(),
        None => serde_json::to_string(&outcome.result.content).unwrap_or_default(),
    };
    serde_json::json!({
        "ok": true,
        "value": value,
        "durationMs": duration_ms,
    })
}
