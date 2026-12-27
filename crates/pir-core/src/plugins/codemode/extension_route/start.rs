use super::*;

/// Start one extension sandbox run (`CodemodeSandboxBase.execute()` /
/// `.start()`; DRIFT §2.3 item 2). `session_executor` is the host session's
/// in-flight nested executor (the fallback for tool names the sandbox did not
/// declare), or `None` when the runtime has none. It is only probed for
/// presence here (the run advertises the session-tools proxy; the calls
/// themselves resolve the executor per `codemodeSessionCall`), so an `Arc`
/// from the runtime registry is enough and no executor value is cloned.
///
/// Returns `{"id": N}` — the session id to poll — or `{"error": "..."}` for a
/// request the host refuses outright (a malformed payload, an invalid
/// `startedAt`/`seed`, duplicate tool/script names, a `RESERVED_GLOBALS`
/// shadow — upstream throws for all of these before a VM starts).
pub fn start_extension_run(
    request_json: &str,
    session_executor: Option<Arc<NestedToolExecutor>>,
) -> String {
    let request: ExtensionRunRequest = match serde_json::from_str(request_json) {
        Ok(request) => request,
        Err(error) => {
            return serde_json::json!({ "error": format!("invalid codemode run request: {error}") })
                .to_string()
        }
    };
    let Some(mode) = SandboxRunMode::parse(&request.mode) else {
        return serde_json::json!({
            "error": format!("unknown codemode sandbox mode \"{}\"", request.mode),
        })
        .to_string();
    };
    let deterministic = mode == SandboxRunMode::Deterministic;
    // The JS base class validates too (upstream throws synchronously there);
    // the host repeats the checks because the payload crosses a boundary a
    // script could not, and a bad run must fail closed.
    if deterministic {
        let started_at = request.started_at.unwrap_or(f64::NAN);
        if !started_at.is_finite() || started_at < 0.0 {
            return serde_json::json!({
                "error": "startedAt must be a non-negative number of milliseconds since the epoch",
            })
            .to_string();
        }
        let seed = request.seed.unwrap_or(f64::NAN);
        if !(seed.is_finite() && seed >= 0.0 && seed <= u32::MAX as f64 && seed.fract() == 0.0) {
            return serde_json::json!({ "error": "seed must be a 32-bit unsigned integer" })
                .to_string();
        }
    }
    let mut tool_names = std::collections::HashSet::new();
    let mut script_names = std::collections::HashSet::new();
    let mut declared_tools = std::collections::HashSet::new();
    for tool in &request.tools {
        if !tool_names.insert(tool.name.clone()) {
            return serde_json::json!({ "error": "Tool names must be unique" }).to_string();
        }
        let js_name = tool
            .js_name
            .clone()
            .unwrap_or_else(|| to_codemode_identifier(&tool.name));
        if !script_names.insert(js_name.clone()) {
            return serde_json::json!({ "error": "Tool script names must be unique" }).to_string();
        }
        declared_tools.insert(tool.name.clone());
        declared_tools.insert(js_name);
    }
    let mut declared_globals = std::collections::HashSet::new();
    for global in &request.globals {
        if !declared_globals.insert(global.name.clone()) {
            return serde_json::json!({
                "error": format!("Global \"{}\" is already registered", global.name),
            })
            .to_string();
        }
    }
    let store = match &request.store {
        JsonValue::Null => "{}".to_owned(),
        JsonValue::Object(_) => request.store.to_string(),
        other => {
            return serde_json::json!({
                "error": format!("store must be an object, got {}", json_kind(other)),
            })
            .to_string()
        }
    };
    let timeout = match request.timeout_ms {
        Some(ms) if ms.is_finite() && ms >= 0.0 => {
            Some(Duration::from_millis(ms.min(u32::MAX as f64) as u64))
        }
        Some(_) => {
            return serde_json::json!({ "error": "timeoutMs must be a non-negative number" })
                .to_string()
        }
        // Upstream: `execute()` uses the sandbox's `timeoutMs ?? 300000`;
        // `start()` defaults to no deadline at all.
        None if deterministic => None,
        None => Some(Duration::from_millis(CODEMODE_DEFAULT_TIMEOUT_MS)),
    };
    // The run task and the JS-side polls need a runtime to live on; the VMs
    // themselves run on the sandbox thread.
    if tokio::runtime::Handle::try_current().is_err() {
        return serde_json::json!({
            "error": "codemode must run inside a tokio runtime",
        })
        .to_string();
    }

    let session = Arc::new(SandboxSession {
        mode,
        events: StdMutex::new(EventQueue::default()),
        events_space: std::sync::Condvar::new(),
        notify: tokio::sync::Notify::new(),
        pending: StdMutex::new(std::collections::HashMap::new()),
        next_call_id: std::sync::atomic::AtomicU64::new(0),
        calls: Arc::default(),
        progress: Arc::default(),
        abort: AbortSignal::new(),
        finished: std::sync::atomic::AtomicBool::new(false),
        detached: std::sync::atomic::AtomicBool::new(false),
        poll_active: std::sync::atomic::AtomicBool::new(false),
    });
    let id = next_extension_run_id();
    extension_runs()
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .insert(id, Arc::clone(&session));

    let responder = Arc::new(ExtensionResponder {
        session: Arc::clone(&session),
        declared_tools: Arc::new(declared_tools),
        declared_globals: Arc::new(declared_globals),
        session_tools: session_executor.is_some(),
        deterministic,
    });
    // The extension sandbox route runs host-side without a tool-context cwd;
    // resolve its heap cap from the process-wide codemode config (settings of
    // the process working directory, env override included). The config is
    // read once and refreshed by the codemode plugin's `/reload` — not once
    // per run.
    let sandbox_memory_bytes = cached_codemode_config().sandbox_memory_bytes;
    let limits =
        SandboxLimits::for_extension_run(DEFAULT_INLINE_BUDGET, timeout, sandbox_memory_bytes);
    let code = request.code.clone();
    let extras = ExtensionRunExtras {
        declared_tools: serde_json::to_string(&request.tools).unwrap_or_else(|_| "[]".to_owned()),
        globals: serde_json::to_string(&request.globals).unwrap_or_else(|_| "[]".to_owned()),
        store,
        deterministic: if deterministic {
            Some((
                request.started_at.unwrap_or(0.0),
                request.seed.unwrap_or(0.0),
            ))
        } else {
            None
        },
        session: Arc::clone(&session),
    };
    let run_session = Arc::clone(&session);
    tokio::spawn(async move {
        if deterministic {
            run_session.push_event(serde_json::json!({
                "type": "started",
                "fingerprint": extension_engine_fingerprint(),
            }));
        }
        let (_builtin_outcome, report) = run_sandbox_report(
            &code,
            None,
            ScriptRouting::Custom(responder),
            Some(run_session.abort.clone()),
            limits,
            Some(Arc::clone(&run_session.progress)),
            Some(extras),
        )
        .await;
        let result = extension_result_json(&run_session, &report);
        // Answer the outcome before failing the still-pending calls: a script
        // that ended with calls in flight keeps their "cancelled" records
        // (upstream `finish()`).
        run_session.push_event(serde_json::json!({ "type": "done", "result": result }));
        run_session.finish();
        // Do NOT remove the session here: `done` was only queued, and the
        // registry removal must not race the single JS poll that still has to
        // read it. `next_extension_event` retires the run when that poll pops
        // the `done` event (the contract documented on the host fn).
    });

    serde_json::json!({ "id": id }).to_string()
}
