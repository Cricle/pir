use super::*;

/// In-process sandbox run used by the cancellation test (E-2/E11).
///
/// Runs `code` through the exact spawn / `SandboxThread` guard path the public
/// routes use, but with no tools and no worker process, and returns the run's
/// error head (or its output). Dropping the returned future is the
/// cancellation signal: the script must stop and [`sandbox_threads_alive`]
/// must fall back to its baseline well before `timeout_ms`.
#[doc(hidden)]
pub async fn run_sandbox_for_tests(code: &str, timeout_ms: u64) -> String {
    struct NoTools;
    impl ScriptToolResponder for NoTools {
        fn call(
            &self,
            _target: ScriptTarget,
            name: String,
            _args_json: String,
        ) -> BoxFuture<'static, ToolCallReply> {
            Box::pin(async move { ToolCallReply::failed(format!("no tool: {name}")) })
        }
    }
    let limits = SandboxLimits::resolve(
        DEFAULT_INLINE_BUDGET,
        Some(Duration::from_millis(timeout_ms.max(1))),
        None,
    );
    let (outcome, _report) = run_sandbox_report(
        code,
        None,
        ScriptRouting::Custom(Arc::new(NoTools)),
        None,
        limits,
        None,
        None,
    )
    .await;
    outcome.error_head.unwrap_or(outcome.output)
}

/// [`run_sandbox`] plus the structured end of the run, the per-call records
/// and the raw output items (the extension sandbox route reads all three).
///
/// `progress` is the extension route's run progress (delivered/consumed
/// result ordinals + issued call count); `extras` carries the prelude inputs
/// only that route sets (declared tools/globals, store, deterministic
/// clock/randomness). Both are `None` for the builtin path.
pub(in crate::plugins::codemode) async fn run_sandbox_report(
    code: &str,
    allowed_tools: Option<&[String]>,
    routing: ScriptRouting,
    signal: Option<AbortSignal>,
    limits: SandboxLimits,
    progress: Option<Arc<RunProgress>>,
    extras: Option<ExtensionRunExtras>,
) -> (ScriptOutcome, RunReport) {
    // Worker-process isolation first (upstream host.ts/worker.ts): the child
    // only runs JS; tool calls bridge back here. `None` means the worker
    // process is unavailable (spawn/handshake failure, foreign current_exe,
    // or PIR_CODEMODE_WORKER=off) — fall through to the in-process thread
    // sandbox below. The fallback only happens before any script side
    // effect, so re-running the script is safe.
    //
    // The extension sandbox route skips the worker process by construction:
    // its calls must come back to the extension actor (the JS side answers
    // them), so the hop would only add a process boundary without isolation.
    if let ScriptRouting::Session(executor) = &routing {
        if let Some(outcome) = worker::run_in_worker_process(
            code,
            allowed_tools,
            // The worker fn still takes an owned executor (out of this
            // module); one value clone per run — the Arc's benefit is per
            // CALL, where `routing.clone()` is now a refcount bump.
            (**executor).clone(),
            signal.clone(),
            limits,
        )
        .await
        {
            let report = RunReport {
                outcome: RunOutcome {
                    ok: outcome.ok,
                    error_head: outcome.error_head.clone(),
                    ..RunOutcome::default()
                },
                ..RunReport::default()
            };
            return (outcome, report);
        }
    }

    let output = Arc::new(StdMutex::new(OutputBuffer::new(
        limits.max_output_chars,
        limits.max_output_items,
    )));
    // The nested executor runs on the agent-loop runtime; capture its handle
    // before moving to the worker thread.
    let Ok(loop_handle) = tokio::runtime::Handle::try_current() else {
        let head = "Script sandbox failed: codemode must run inside a tokio runtime".to_owned();
        let info = ScriptErrorInfo {
            kind: "sandbox",
            name: None,
            message: head.clone(),
        };
        return (
            ScriptOutcome {
                ok: false,
                output: String::new(),
                error_head: Some(head.clone()),
            },
            RunReport {
                outcome: RunOutcome {
                    ok: false,
                    error_head: Some(head),
                    error: Some(info),
                    ..RunOutcome::default()
                },
                ..RunReport::default()
            },
        );
    };

    let (tx, rx) = tokio::sync::oneshot::channel::<RunReport>();
    let code = code.to_owned();
    let allowed_tools = allowed_tools.map(|names| serde_json::to_string(names).unwrap_or_default());
    let worker_output = Arc::clone(&output);
    // The sandbox thread must not outlive its caller (E11). `signal` is the
    // caller's cancellation signal; when there is none a private one is
    // installed so cancellation has a hook either way. The guard aborts that
    // signal (the sandbox's interrupt handler reads it) and joins the thread
    // when this future is dropped, so a cancelled run cannot keep its OS
    // stack + QuickJS heap alive until its own deadline or stack up behind
    // repeated cancellations.
    let cancel = signal.clone().unwrap_or_default();
    let signal = signal.or_else(|| Some(cancel.clone()));
    // The sandbox grants JS `SANDBOX_JS_STACK_BYTES` of stack
    // (execute_in_runtime); the OS thread reserves the derived budget
    // (`sandbox_thread_stack_bytes`: 2x the JS stack + native headroom), so
    // deep recursion raises QuickJS's RangeError before the OS stack can
    // overflow. A failed spawn drops `tx`, which lands on the "sandbox worker
    // terminated" arm below (defense in depth, same as a panicked worker).
    let spawned = std::thread::Builder::new()
        .name("pir-codemode-sandbox".to_owned())
        .stack_size(sandbox_thread_stack_bytes())
        .spawn(move || {
            let _alive = SandboxThreadAlive::enter();
            let report = match tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
            {
                Ok(worker) => worker.block_on(execute_sandbox(SandboxRun {
                    code,
                    allowed_tools_json: allowed_tools,
                    routing,
                    signal,
                    output: worker_output,
                    loop_handle,
                    limits,
                    progress,
                    extras,
                })),
                Err(error) => RunReport {
                    outcome: RunOutcome {
                        ok: false,
                        error_head: Some(format!(
                            "Script sandbox failed: failed to start the sandbox worker: {error}"
                        )),
                        ..RunOutcome::default()
                    },
                    ..RunReport::default()
                },
            };
            let _ = tx.send(report);
        });
    let thread = SandboxThread::new(cancel, spawned.ok());
    match rx.await {
        Ok(report) => {
            // The report arrived: the script is over and the thread is only
            // unwinding, so joining here is immediate and keeps the lifecycle
            // deterministic.
            thread.join();
            let outcome = assemble_run_outcome(&report, limits);
            let mut report = report;
            report.outcome.error_head = outcome.error_head.clone();
            (outcome, report)
        }
        // A dropped sender means the worker panicked before sending (defense
        // in depth); the guard still joins the (dead) thread.
        Err(_) => {
            thread.join();
            let (items, over_limit) = output
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .take();
            let partial = render_output(&items);
            let head = if over_limit {
                format!(
                    "RangeError: {}",
                    output_limit_error(limits.max_output_chars, limits.max_output_items)
                )
            } else {
                "Script sandbox failed: sandbox worker terminated".to_owned()
            };
            let info = ScriptErrorInfo {
                kind: "sandbox",
                name: None,
                message: head.clone(),
            };
            (
                ScriptOutcome {
                    ok: false,
                    output: pir_builtin_codemode::truncate_to_budget(
                        &partial,
                        limits.inline_budget,
                    ),
                    error_head: Some(head.clone()),
                },
                RunReport {
                    outcome: RunOutcome {
                        ok: false,
                        error_head: Some(head),
                        error: Some(info),
                        ..RunOutcome::default()
                    },
                    items,
                },
            )
        }
    }
}

/// What the sandbox thread reports back: the classified end of the run plus
/// the output items as the script produced them (before rendering).
#[derive(Debug, Default)]
pub(in crate::plugins::codemode) struct RunReport {
    pub(in crate::plugins::codemode) outcome: RunOutcome,
    pub(in crate::plugins::codemode) items: Vec<OutputItem>,
}

/// Assemble the builtin path's text outcome from the structured report
/// (upstream's `done()` rendering: output items + the return value, then the
/// error head).
pub(in crate::plugins::codemode) fn assemble_run_outcome(
    report: &RunReport,
    limits: SandboxLimits,
) -> ScriptOutcome {
    worker::assemble_script_outcome(
        report.outcome.ok,
        report.outcome.error_head.clone(),
        report.outcome.value.clone(),
        report.items.clone(),
        limits,
    )
}

/// The prelude inputs only the extension sandbox route sets.
pub(in crate::plugins::codemode) struct ExtensionRunExtras {
    /// The declared tools as JSON (`[{name, jsName, description}]`).
    pub(in crate::plugins::codemode) declared_tools: String,
    /// The declared globals as JSON (`[{name, spread}]`).
    pub(in crate::plugins::codemode) globals: String,
    /// The script-visible store snapshot as JSON.
    pub(in crate::plugins::codemode) store: String,
    /// `(startedAt, seed)` for a deterministic run.
    pub(in crate::plugins::codemode) deterministic: Option<(f64, f64)>,
    /// The session the VM acknowledges each consumed result to (`__pir_ack`).
    pub(in crate::plugins::codemode) session: Arc<SandboxSession>,
}

/// One sandbox execution's inputs, shared by the worker-thread entry
/// ([`execute_sandbox`]) and its runtime half ([`execute_in_runtime`]).
pub(in crate::plugins::codemode) struct SandboxRun {
    pub(in crate::plugins::codemode) code: String,
    pub(in crate::plugins::codemode) allowed_tools_json: Option<String>,
    pub(in crate::plugins::codemode) routing: ScriptRouting,
    pub(in crate::plugins::codemode) signal: Option<AbortSignal>,
    pub(in crate::plugins::codemode) output: Arc<StdMutex<OutputBuffer>>,
    pub(in crate::plugins::codemode) loop_handle: tokio::runtime::Handle,
    pub(in crate::plugins::codemode) limits: SandboxLimits,
    pub(in crate::plugins::codemode) progress: Option<Arc<RunProgress>>,
    pub(in crate::plugins::codemode) extras: Option<ExtensionRunExtras>,
}

/// Execute one script end-to-end on the worker thread and assemble the
/// `RunReport` (output items + error/timeout classification).
pub(in crate::plugins::codemode) async fn execute_sandbox(run: SandboxRun) -> RunReport {
    let output = Arc::clone(&run.output);
    let limits = run.limits;
    let eval_result = execute_in_runtime(SandboxRun { ..run }).await;

    let outcome = match eval_result {
        Ok(Ok(EvalSuccess {
            value,
            store_writes,
        })) => RunOutcome {
            ok: true,
            // `value` is owned by this match arm and never read again: move
            // the script's return text/JSON into the report instead of
            // cloning it (a script may return a large string or object).
            value: value.text,
            value_json: value.json,
            store_writes: Some(store_writes),
            ..RunOutcome::default()
        },
        Ok(Err(failure)) => RunOutcome {
            ok: false,
            error_head: Some(failure.head),
            error: Some(failure.info),
            ..RunOutcome::default()
        },
        Err(elapsed) => {
            let message = format!("Execution timed out after {} ms", elapsed.as_millis());
            RunOutcome {
                ok: false,
                error_head: Some(format!("Script timed out: {message}")),
                error: Some(ScriptErrorInfo {
                    kind: "timeout",
                    name: None,
                    message,
                }),
                ..RunOutcome::default()
            }
        }
    };
    let (items, over_limit) = output
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .take();
    let mut outcome = outcome;
    // Host-side output-cap enforcement (defense in depth against a tampered
    // prelude wrapper): past the caps the script fails like upstream's
    // `done()` error path. The buffer refused items past the cap, so the
    // buffered output stays bounded.
    if over_limit {
        let text = output_limit_error(limits.max_output_chars, limits.max_output_items);
        outcome.ok = false;
        outcome.error_head = Some(format!("RangeError: {text}"));
        outcome.error = Some(ScriptErrorInfo {
            kind: "script",
            name: Some("RangeError".to_owned()),
            message: text,
        });
    }
    RunReport { outcome, items }
}

/// The script's top-level return value: the builtin path's text form (the
/// prelude's `__pir_fmt`) plus the strict JSON text the extension sandbox
/// route resolves `CodemodeResult.value` from (`None` = `undefined`, which is
/// what `exit()` / a bare `return` produce; an explicit `return null` is the
/// JSON text `null`).
#[derive(Debug, Clone, Default)]
pub(in crate::plugins::codemode) struct ReturnValue {
    pub(in crate::plugins::codemode) text: Option<String>,
    pub(in crate::plugins::codemode) json: Option<String>,
}

/// A successful eval: the return value plus the script's `store()` writes.
#[derive(Debug, Clone, Default)]
pub(in crate::plugins::codemode) struct EvalSuccess {
    pub(in crate::plugins::codemode) value: ReturnValue,
    pub(in crate::plugins::codemode) store_writes: JsonValue,
}

/// A failed eval, classified for both outcome faces.
#[derive(Debug, Clone)]
pub(in crate::plugins::codemode) struct EvalFailure {
    /// The builtin path's error head (upstream `formatError`).
    pub(in crate::plugins::codemode) head: String,
    /// The structured error (extension sandbox route).
    pub(in crate::plugins::codemode) info: ScriptErrorInfo,
}

/// The inner runtime execution: build the runtime, register the bridge, eval
/// the prelude + script, and produce `Ok(Ok(success))` /
/// `Ok(Err(script error))` / `Err(elapsed)`.
pub(in crate::plugins::codemode) async fn execute_in_runtime(
    run: SandboxRun,
) -> Result<Result<EvalSuccess, EvalFailure>, Duration> {
    let SandboxRun {
        code,
        allowed_tools_json,
        routing,
        signal,
        output,
        loop_handle,
        limits,
        progress,
        extras,
    } = run;
    use rquickjs::prelude::{Async as JsAsync, Func};
    use rquickjs::promise::MaybePromise;
    use rquickjs::{AsyncContext, AsyncRuntime};

    let deadline: Arc<StdMutex<Option<Instant>>> = Arc::default();
    let runtime = match AsyncRuntime::new() {
        Ok(runtime) => runtime,
        Err(error) => {
            return Ok(Err(EvalFailure {
                head: format!("failed to start the codemode sandbox: {error}"),
                info: ScriptErrorInfo {
                    kind: "sandbox",
                    name: None,
                    message: format!("failed to start the codemode sandbox: {error}"),
                },
            }))
        }
    };
    // The JS stack budget the sandbox thread's OS stack is derived from
    // (`sandbox_thread_stack_bytes`): the 1 MiB engine default RangeErrors far
    // too early for real recursive scripts.
    runtime.set_max_stack_size(SANDBOX_JS_STACK_BYTES).await;
    // Heap cap from `codemode.sandboxMemoryMb` (default 128 MiB);
    // `PIR_CODEMODE_MEMORY_MB=0` / `sandboxMemoryMb: 0` = no cap.
    if let Some(memory_bytes) = limits.memory_bytes {
        runtime.set_memory_limit(memory_bytes).await;
    }
    // Interrupt handler: aborts the JS job once the deadline passes OR the
    // run's abort signal fires, so a runaway loop is actually stopped (not
    // just timed out from outside) and cancellation is honored mid-script —
    // a compute-bound loop cannot burn CPU until the deadline.
    {
        let deadline = Arc::clone(&deadline);
        let interrupt_signal = signal.clone();
        runtime
            .set_interrupt_handler(Some(Box::new(move || {
                if interrupt_signal
                    .as_ref()
                    .is_some_and(|signal| signal.is_aborted())
                {
                    return true;
                }
                let guard = deadline
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                match *guard {
                    Some(deadline) => Instant::now() >= deadline,
                    None => false,
                }
            })))
            .await;
    }
    let ctx = match AsyncContext::full(&runtime).await {
        Ok(ctx) => ctx,
        Err(error) => {
            return Ok(Err(EvalFailure {
                head: format!("failed to start the codemode sandbox: {error}"),
                info: ScriptErrorInfo {
                    kind: "sandbox",
                    name: None,
                    message: format!("failed to start the codemode sandbox: {error}"),
                },
            }))
        }
    };

    // The single host capability: one call bridge for `tools.<name>()`
    // (target `tool`) and one for declared globals (target `global`). Reply
    // shape: {"ok":bool,"value"?:string,"json"?:bool,"error"?:string,
    // "properties"?:{...},"clock"?:number} — `json` marks `value` as
    // structured output (upstream resolves outputSchema tools to
    // structuredContent), `properties` ride a rejection's Error, and `clock`
    // is the deterministic run's VM clock for the result being processed.
    //
    // The bridge itself enforces the allowlist (the prelude's Proxy is only
    // the first gate — the raw bridge must not be a script-reachable bypass
    // around it). Parsed once from the same JSON the Proxy's captured list
    // is built from.
    let allowed_tools: Option<Arc<[String]>> = allowed_tools_json
        .as_deref()
        .and_then(|json| serde_json::from_str::<Vec<String>>(json).ok())
        .map(Arc::from);
    {
        let output = Arc::clone(&output);
        let bridge_routing = routing.clone();
        // Call records of the builtin/session path: the builtin tool's result
        // text does not carry them (its nested-call record lives on the agent
        // loop's tool result), so this list is only read by the extension
        // route — which records into its own session instead.
        let bridge_calls: Arc<StdMutex<Vec<ScriptCallRecord>>> = Arc::default();
        let bridge_signal = signal.clone();
        let bridge_progress = progress.clone();
        let registered = ctx
            .async_with(async |js_ctx| {
                let globals = js_ctx.globals();
                let output = Arc::clone(&output);
                // Registered as `__pir_hostOutput`: the prelude wraps it with
                // the output-cap accounting (see SANDBOX_PRELUDE).
                globals.set(
                    "__pir_hostOutput",
                    Func::from(move |kind: String, text: String| {
                        output
                            .lock()
                            .unwrap_or_else(std::sync::PoisonError::into_inner)
                            .push(if kind == "console" { "console" } else { "text" }, text);
                    }),
                )?;
                // Host-configured output caps for the prelude's accounting.
                js_ctx.eval::<(), _>(format!(
                    "globalThis.__pir_maxOutputChars = {}; globalThis.__pir_maxOutputItems = {};",
                    limits.max_output_chars, limits.max_output_items
                ))?;

                // One responder shared by both bridges: the allowlist /
                // aborted / `codemode` guards are identical, and only the
                // call routing differs.
                let respond = {
                    let routing = bridge_routing.clone();
                    let calls = Arc::clone(&bridge_calls);
                    let signal = bridge_signal.clone();
                    let progress = bridge_progress.clone();
                    let allowed = allowed_tools.clone();
                    let loop_handle = loop_handle.clone();
                    move |target: ScriptTarget, name: String, args_json: String| {
                        let routing = routing.clone();
                        let calls = Arc::clone(&calls);
                        let signal = signal.clone();
                        let progress = progress.clone();
                        let allowed = allowed.clone();
                        let loop_handle = loop_handle.clone();
                        async move {
                            call_script_tool(ScriptToolCall {
                                target,
                                name,
                                args_json,
                                routing,
                                calls,
                                signal,
                                progress,
                                allowed,
                                loop_handle,
                            })
                            .await
                        }
                    }
                };
                let tool_respond = respond.clone();
                globals.set(
                    "__pir_callTool",
                    Func::from(JsAsync(
                        move |target: String, name: String, args_json: String| {
                            let respond = tool_respond.clone();
                            async move {
                                respond(ScriptTarget::from_str(&target), name, args_json)
                                    .await
                                    .to_bridge_json()
                            }
                        },
                    )),
                )?;
                let global_respond = respond;
                globals.set(
                    "__pir_callGlobal",
                    Func::from(JsAsync(
                        move |target: String, name: String, args_json: String| {
                            let respond = global_respond.clone();
                            async move {
                                respond(ScriptTarget::from_str(&target), name, args_json)
                                    .await
                                    .to_bridge_json()
                            }
                        },
                    )),
                )?;
                // Allowlist default: everything (replaced before the prelude
                // runs when a `tools` list was requested — the prelude
                // captures the list into its closure and clears the global,
                // so the script can neither widen it nor reach the raw
                // bridge). A JSON array literal is a valid JS expression.
                js_ctx.eval::<(), _>("globalThis.__pir_allowedTools = null;")?;
                if let Some(allowed) = &allowed_tools_json {
                    js_ctx.eval::<(), _>(format!("globalThis.__pir_allowedTools = {allowed};"))?;
                }
                // Extension-route prelude inputs: the declared table, the
                // globals, the store snapshot, the deterministic clock/seed
                // and the per-result acknowledge. All absent for the builtin
                // `codemode` tool (its reduced prelude is a documented
                // deviation).
                if let Some(extras) = &extras {
                    let literal = |json: &str| {
                        serde_json::to_string(json).unwrap_or_else(|_| "\"\"".to_owned())
                    };
                    js_ctx.eval::<(), _>(format!(
                        "globalThis.__pir_declaredTools = {};",
                        literal(&extras.declared_tools)
                    ))?;
                    js_ctx.eval::<(), _>(format!(
                        "globalThis.__pir_globals = {};",
                        literal(&extras.globals)
                    ))?;
                    js_ctx.eval::<(), _>(format!(
                        "globalThis.__pir_store = {};",
                        literal(&extras.store)
                    ))?;
                    // A deterministic run's script sees exactly its declared
                    // tools (upstream, a closed table); an `execute()` run
                    // additionally keeps the live-registry fallback for names
                    // it did not declare (see SANDBOX_PRELUDE).
                    js_ctx.eval::<(), _>(format!(
                        "globalThis.__pir_toolsClosed = {};",
                        if extras.deterministic.is_some() {
                            "true"
                        } else {
                            "false"
                        }
                    ))?;
                    if let Some((started_at, seed)) = extras.deterministic {
                        js_ctx.eval::<(), _>(format!(
                            "globalThis.__pir_clock = {}; globalThis.__pir_seed = {};",
                            started_at, seed
                        ))?;
                    }
                    let ack_session = Arc::clone(&extras.session);
                    globals.set("__pir_ack", Func::from(move || ack_session.acknowledge()))?;
                }
                js_ctx.eval::<(), _>(SANDBOX_PRELUDE)?;
                Ok::<_, rquickjs::Error>(())
            })
            .await;
        if let Err(error) = registered {
            return Ok(Err(EvalFailure {
                head: format!("failed to prepare the codemode sandbox: {error}"),
                info: ScriptErrorInfo {
                    kind: "sandbox",
                    name: None,
                    message: format!("failed to prepare the codemode sandbox: {error}"),
                },
            }));
        }
    }

    // Arm the interrupt deadline and eval the script under the timeout (the
    // `@options` `timeout_ms` when set, else the default sandbox timeout).
    // `None` = no deadline (a deterministic `start()` run): only the abort
    // signal can stop it.
    let timeout = limits.timeout;
    let started = Instant::now();
    *deadline
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner) = timeout.map(|t| started + t);
    let call = ctx.async_with(async |js_ctx| {
        let run: rquickjs::Function = js_ctx.globals().get("__pir_run")?;
        let result: MaybePromise = run.call((code,))?;
        result.into_future::<String>().await
    });
    let outcome = match timeout {
        Some(timeout) => tokio::time::timeout(timeout, call).await,
        None => Ok(call.await),
    };
    // Disarm regardless of outcome.
    *deadline
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner) = None;

    match outcome {
        Ok(Ok(reply_json)) => {
            // The script's `store()` writes are read while the runtime is
            // still alive (upstream reports them with a successful `done`).
            let store_writes = read_store_writes(&ctx).await;
            recover(&ctx, &runtime).await;
            let parsed: JsonValue = serde_json::from_str(&reply_json).unwrap_or(JsonValue::Null);
            if parsed.get("ok").and_then(JsonValue::as_bool) == Some(true) {
                // `json` is the strict JSON text of the return value; its
                // absence means the script produced `undefined` (`exit()`, a
                // bare `return`, or a value JSON cannot represent).
                Ok(Ok(EvalSuccess {
                    value: ReturnValue {
                        text: parsed
                            .get("value")
                            .and_then(JsonValue::as_str)
                            .map(str::to_owned),
                        json: parsed
                            .get("json")
                            .and_then(JsonValue::as_str)
                            .map(str::to_owned),
                    },
                    store_writes,
                }))
            } else {
                // Upstream error head (formatError): `${name}: ${message}`,
                // with the name defaulting to "Error" for thrown non-Error
                // values (the prelude serializes {name, error}).
                let message = parsed
                    .get("error")
                    .and_then(JsonValue::as_str)
                    .unwrap_or("unknown script error");
                let name = match parsed.get("name").and_then(JsonValue::as_str) {
                    Some(name) if !name.is_empty() => Some(name.to_owned()),
                    _ => None,
                };
                let head = match &name {
                    Some(name) => format!("{name}: {message}"),
                    None => format!("Error: {message}"),
                };
                Ok(Err(EvalFailure {
                    head,
                    info: ScriptErrorInfo {
                        kind: "script",
                        name,
                        message: message.to_owned(),
                    },
                }))
            }
        }
        Ok(Err(js_error)) => {
            let aborted = signal.as_ref().is_some_and(|signal| signal.is_aborted());
            let head = format!("script execution failed: {js_error}");
            // `__pir_run` catches script errors itself, so this path means the
            // JS job was interrupted (the uncatchable interrupt exception) or
            // a host bridge failed. Classify the two intended interrupt
            // triggers — the caller's abort and the deadline — as upstream's
            // `aborted`/`timeout` rather than a sandbox failure; whichever of
            // the interrupt handler and the tokio deadline noticed first, the
            // face is the same.
            let deadline_passed = timeout.is_some_and(|timeout| started.elapsed() >= timeout);
            let info = if aborted {
                ScriptErrorInfo {
                    kind: "aborted",
                    name: None,
                    message: "Execution aborted".to_owned(),
                }
            } else if deadline_passed {
                let message = format!(
                    "Execution timed out after {} ms",
                    timeout.unwrap_or_default().as_millis()
                );
                ScriptErrorInfo {
                    kind: "timeout",
                    name: None,
                    message,
                }
            } else {
                ScriptErrorInfo {
                    kind: "sandbox",
                    name: None,
                    message: head.clone(),
                }
            };
            recover(&ctx, &runtime).await;
            Ok(Err(EvalFailure { head, info }))
        }
        Err(_elapsed) => Err(started.elapsed()),
    }
}

/// One script-originated tool call handed to the host bridge.
pub(in crate::plugins::codemode) struct ScriptToolCall {
    pub(in crate::plugins::codemode) target: ScriptTarget,
    pub(in crate::plugins::codemode) name: String,
    pub(in crate::plugins::codemode) args_json: String,
    pub(in crate::plugins::codemode) routing: ScriptRouting,
    pub(in crate::plugins::codemode) calls: Arc<StdMutex<Vec<ScriptCallRecord>>>,
    pub(in crate::plugins::codemode) signal: Option<AbortSignal>,
    pub(in crate::plugins::codemode) progress: Option<Arc<RunProgress>>,
    pub(in crate::plugins::codemode) allowed: Option<Arc<[String]>>,
    pub(in crate::plugins::codemode) loop_handle: tokio::runtime::Handle,
}

/// One script call: the shared guard rails, then the routing's responder.
pub(in crate::plugins::codemode) async fn call_script_tool(call: ScriptToolCall) -> ToolCallReply {
    let ScriptToolCall {
        target,
        name,
        args_json,
        routing,
        calls,
        signal,
        progress,
        allowed,
        loop_handle,
    } = call;
    if name == "codemode" {
        return ToolCallReply::failed("scripts must not start other scripts".to_owned());
    }
    // Whitelist enforcement at the bridge (the gate behind the prelude's
    // Proxy): a name outside the list gets the standard tool-failure reply,
    // the same observable effect as the Proxy denial.
    if allowlist_rejects(allowed.as_deref(), &name) {
        return ToolCallReply::failed(allowlist_error_text(&name));
    }
    if signal.as_ref().is_some_and(|signal| signal.is_aborted()) {
        return ToolCallReply::failed("aborted".to_owned());
    }
    if let Some(progress) = &progress {
        progress
            .issued
            .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
    }
    match routing {
        ScriptRouting::Custom(responder) => responder.call(target, name, args_json).await,
        ScriptRouting::Session(executor) => {
            execute_via_session(executor, loop_handle, target, name, args_json, calls).await
        }
    }
}

/// Read the script's `store()` writes (`__pir_storeWritesJson`, installed by
/// the prelude only when the run was given a store snapshot).
pub(in crate::plugins::codemode) async fn read_store_writes(
    ctx: &rquickjs::AsyncContext,
) -> JsonValue {
    let collected = ctx
        .async_with(async |js_ctx| {
            let reader: Option<rquickjs::Function> =
                js_ctx.globals().get("__pir_storeWritesJson").ok();
            match reader {
                Some(reader) => reader.call::<_, String>(()).ok(),
                None => None,
            }
        })
        .await;
    match collected {
        Some(json) => decode_store_writes(&json),
        None => serde_json::json!({ "set": {}, "delete": [] }),
    }
}

/// Decode the prelude's `[[key, json] | [key]]` write list into upstream's
/// `CodemodeStoreWrites` (`{set: {...}, delete: [...]}`).
pub(in crate::plugins::codemode) fn decode_store_writes(json: &str) -> JsonValue {
    let mut set = serde_json::Map::new();
    let mut delete = Vec::new();
    if let Ok(entries) = serde_json::from_str::<Vec<JsonValue>>(json) {
        for entry in entries {
            let Some(entry) = entry.as_array() else {
                continue;
            };
            let Some(key) = entry.first().and_then(JsonValue::as_str) else {
                continue;
            };
            match entry.get(1) {
                Some(value) => {
                    if let Ok(parsed) =
                        serde_json::from_str::<JsonValue>(value.as_str().unwrap_or_default())
                    {
                        set.insert(key.to_owned(), parsed);
                    }
                }
                None => delete.push(JsonValue::String(key.to_owned())),
            }
        }
    }
    serde_json::json!({ "set": JsonValue::Object(set), "delete": delete })
}
