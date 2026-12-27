use super::*;

/// Build the upstream `CodemodeResult` JSON from a finished run.
pub(in crate::plugins::codemode) fn extension_result_json(
    session: &SandboxSession,
    run: &RunReport,
) -> JsonValue {
    let report = &run.outcome;
    let output: Vec<JsonValue> = run
        .items
        .iter()
        .map(|item| {
            let mut entry = serde_json::Map::new();
            entry.insert("type".to_owned(), JsonValue::String("text".to_owned()));
            entry.insert("text".to_owned(), JsonValue::String(item.text.clone()));
            if item.kind == "console" {
                entry.insert("console".to_owned(), JsonValue::Bool(true));
            }
            JsonValue::Object(entry)
        })
        .collect();
    let calls: Vec<JsonValue> = session
        .calls
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .iter()
        .map(ScriptCallRecord::to_json)
        .collect();
    let during = if session.mode == SandboxRunMode::Deterministic {
        Some(serde_json::json!({
            "seq": session.progress.consumed(),
            "issued": session.progress.issued(),
        }))
    } else {
        None
    };
    match &report.error {
        None => {
            let mut result = serde_json::json!({
                "ok": true,
                "output": output,
                "calls": calls,
                "storeWrites": report
                    .store_writes
                    .clone()
                    .unwrap_or_else(|| serde_json::json!({ "set": {}, "delete": [] })),
            });
            if let Some(json) = &report.value_json {
                let value = serde_json::from_str::<JsonValue>(json).unwrap_or(JsonValue::Null);
                result["value"] = value;
            } else {
                // Upstream: `exit()` / a bare `return` completes with
                // `value: undefined`, which JSON cannot carry — the JS shim
                // reads the missing key as `undefined`.
                result["undefined"] = JsonValue::Bool(true);
            }
            if let Some(during) = during {
                result["during"] = during;
            }
            result
        }
        Some(error) => {
            let mut error_json = serde_json::json!({
                "kind": error.kind,
                "message": error.message,
            });
            if let Some(name) = &error.name {
                error_json["name"] = JsonValue::String(name.clone());
            }
            let mut result = serde_json::json!({
                "ok": false,
                "error": error_json,
                "output": output,
                "calls": calls,
            });
            if let Some(during) = during {
                result["during"] = during;
            }
            result
        }
    }
}

/// The next event of one extension sandbox run, as JSON. An unknown or
/// already-retired session answers `{"type":"error",...}` (the JS side settles
/// the promise with a `sandbox` failure).
///
/// A run is retired from the registry by the poll that drains its terminal
/// `done` event, not by the task that produced it. Retiring eagerly after the
/// push raced the consumer: the producer could push `done`, mark the run
/// finished and remove it in the same scheduling slice, so the consumer's
/// next poll found no session and reported "run N is not active" instead of
/// the outcome (the 300-call queue-bound fixture hit this on ~2/3 of runs).
pub async fn next_extension_event(run_id: u64) -> String {
    let session = extension_runs()
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .get(&run_id)
        .cloned();
    let Some(session) = session else {
        return serde_json::json!({
            "type": "error",
            "message": format!("codemode run {run_id} is not active"),
        })
        .to_string();
    };
    // L18: one consumer only. Registering the guard here (before any await)
    // also covers a cancelled poll: the future's drop resets the flag.
    if session
        .poll_active
        .swap(true, std::sync::atomic::Ordering::SeqCst)
    {
        return serde_json::json!({
            "type": "error",
            "message": format!("codemode run {run_id} already has a poll in flight"),
        })
        .to_string();
    }
    struct PollGuard<'a>(&'a std::sync::atomic::AtomicBool);
    impl Drop for PollGuard<'_> {
        fn drop(&mut self) {
            self.0.store(false, std::sync::atomic::Ordering::SeqCst);
        }
    }
    let _poll_guard = PollGuard(&session.poll_active);
    let line = session.next_event().await;
    // `done` is the last event the producer ever queues (the run task has
    // finished before pushing it), so the pop is the last read and the
    // session can be dropped.
    if is_done_event(&line) {
        extension_runs()
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .remove(&run_id);
    }
    line
}
