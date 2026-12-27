use super::*;

// ---------------------------------------------------------------------------
// Shared outcome assembly (used by BOTH the thread sandbox and the
// worker-process parent loop)
// ---------------------------------------------------------------------------

/// Assemble the model-visible [`ScriptOutcome`] from a script classification
/// plus the output items the run produced (upstream `execute.ts`: the output
/// items — with the return value appended as one text item — then the error
/// head). Shared by the thread sandbox's `execute_sandbox` and the
/// worker-process parent loop so both keep the exact caps/truncation
/// semantics; the output-cap enforcement itself happens where the buffer is
/// drained (the caller knows whether the buffer refused an item).
pub(in crate::plugins::codemode) fn assemble_script_outcome(
    ok: bool,
    error_head: Option<String>,
    return_value: Option<String>,
    items: Vec<OutputItem>,
    limits: SandboxLimits,
) -> ScriptOutcome {
    let mut items = items;
    // A top-level `return <value>` adds output (upstream contract); `exit()`
    // and a bare `return` produce no value item.
    if ok {
        // `return_value` is `None` only when the script completed without a
        // value (`exit()` / a bare `return`); an explicit `return null`
        // arrives as the text "null" and is output, like upstream
        // `outputText(null)`.
        if let Some(value) = return_value {
            items.push(OutputItem {
                kind: "text",
                text: value,
            });
        }
    }
    let partial = crate::plugins::codemode::render_output(&items);
    // The error travels separately (upstream `formatError` appends it after
    // the output items), so head-truncation of the output can never cut it
    // off.
    let output_text = pir_builtin_codemode::truncate_to_budget(&partial, limits.inline_budget);
    ScriptOutcome {
        ok,
        output: output_text,
        error_head,
    }
}

// ---------------------------------------------------------------------------
// The worker child process: `pir __codemode-worker`
// ---------------------------------------------------------------------------

/// Parsed init frame (the child's whole view of the run).
pub(in crate::plugins::codemode) struct WorkerInit {
    pub(in crate::plugins::codemode) code: String,
    pub(in crate::plugins::codemode) allowed_tools: Option<Vec<String>>,
    pub(in crate::plugins::codemode) max_output_chars: usize,
    pub(in crate::plugins::codemode) max_output_items: usize,
    pub(in crate::plugins::codemode) timeout: Duration,
    /// QuickJS heap cap in bytes (`None` = no cap).
    pub(in crate::plugins::codemode) memory_bytes: Option<usize>,
}

/// A `result` reply routed to a pending bridge call.
pub(in crate::plugins::codemode) struct ToolReply {
    pub(in crate::plugins::codemode) ok: bool,
    pub(in crate::plugins::codemode) value: String,
    pub(in crate::plugins::codemode) json: bool,
    pub(in crate::plugins::codemode) error: Option<String>,
}

/// Pending bridge calls: call id → the one-shot sender the awaiting bridge
/// closure polls. The stdin reader thread resolves them.
pub(in crate::plugins::codemode) type PendingMap =
    Arc<StdMutex<HashMap<u64, tokio::sync::oneshot::Sender<ToolReply>>>>;

/// In-flight parent-side tool-call tasks (one spawned tokio task per `Call`
/// frame). The parent event loop collects their
/// [`tokio::task::JoinHandle`]s here so every teardown path can cancel or
/// await whatever is still running: the init frame's timeout is a hard
/// deadline for the WHOLE script, including tool calls, so a timed-out or
/// aborted script must not leave a tool executing in the background.
pub type ToolTaskSet = Arc<StdMutex<Vec<tokio::task::JoinHandle<()>>>>;

/// How the child's script run ended.
pub(in crate::plugins::codemode) enum WorkerExit {
    Done(ScriptDone),
    Crash(String),
}

/// The `done` payload (see [`WorkerEvent::Done`]).
pub(in crate::plugins::codemode) struct ScriptDone {
    pub(in crate::plugins::codemode) ok: bool,
    pub(in crate::plugins::codemode) value: Option<String>,
    pub(in crate::plugins::codemode) name: Option<String>,
    pub(in crate::plugins::codemode) error: Option<String>,
    pub(in crate::plugins::codemode) head: Option<String>,
}

impl ScriptDone {
    /// A verbatim-head failure (worker-side setup errors, JS errors, the
    /// deadline): the parent must not re-classify these.
    pub(in crate::plugins::codemode) fn failed(head: String) -> Self {
        Self {
            ok: false,
            value: None,
            name: None,
            error: None,
            head: Some(head),
        }
    }
}

/// Write one event frame to stdout (locked, flushed, `\n`-terminated, UTF-8
/// by construction — serde only produces valid UTF-8 text). The frame-size
/// definition is enforced BEFORE the write: an over-cap frame is refused
/// with [`frame_over_limit_message`] as an `InvalidData` error (nothing is
/// written), so an over-cap frame is never delivered and then judged by the
/// parent's reader.
pub(in crate::plugins::codemode) fn write_event(frame: &WorkerEvent) -> std::io::Result<()> {
    let line = match checked_event_line(frame)? {
        Ok(line) => line,
        Err(bytes) => {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                frame_over_limit_message(bytes),
            ))
        }
    };
    write_out_line(&line)
}

/// The hidden-subcommand entry point (`main.rs` intercepts
/// `pir __codemode-worker`). Reads the versioned JSON-lines protocol from
/// stdin and writes event frames to stdout; exits quietly on EOF before the
/// init frame. The script budget semantics are the thread sandbox's: the
/// same prelude, the same QuickJS memory limit and interrupt-handler
/// deadline mechanics, and output-cap accounting in the prelude (mirrored by
/// the parent's buffer).
pub fn run_worker_main() -> crate::Result<()> {
    // First frame must be the init frame; EOF before it exits quietly.
    let init = {
        let mut line = String::new();
        // Bounded read: one frame, capped at the effective frame-size limit
        // (`frame_line_cap()`; the +1 lets read_line see the newline of an
        // exactly-at-cap line, so the verdict below is "over the cap", never
        // a silent truncation).
        let read = {
            let stdin = std::io::stdin();
            let mut lock = stdin.lock();
            lock.by_ref()
                .take((crate::plugins::codemode::frame_line_cap() + 1) as u64)
                .read_line(&mut line)
                .unwrap_or(0)
        };
        if read == 0 {
            return Ok(());
        }
        if read as usize > crate::plugins::codemode::frame_line_cap() {
            let _ = write_event(&WorkerEvent::Crash {
                v: CODEMODE_WORKER_PROTOCOL_VERSION,
                message: frame_size_limit_message(),
            });
            return Ok(());
        }
        match decode_request(&line) {
            Ok(WorkerRequest::Init {
                code,
                allowed_tools,
                max_output_chars,
                max_output_items,
                timeout_ms,
                memory_bytes,
                ..
            }) => WorkerInit {
                code,
                allowed_tools,
                max_output_chars,
                max_output_items,
                timeout: Duration::from_millis(timeout_ms.max(1)),
                memory_bytes: memory_bytes
                    .map(|bytes| usize::try_from(bytes).unwrap_or(usize::MAX)),
            },
            _ => {
                let _ = write_event(&WorkerEvent::Crash {
                    v: CODEMODE_WORKER_PROTOCOL_VERSION,
                    message: "invalid or unsupported init frame".to_owned(),
                });
                return Ok(());
            }
        }
    };
    let _ = write_event(&WorkerEvent::Ready {
        v: CODEMODE_WORKER_PROTOCOL_VERSION,
    });

    let pending: PendingMap = Arc::default();
    let abort_flag = Arc::new(AtomicBool::new(false));
    let reader = spawn_reader_thread(Arc::clone(&pending), Arc::clone(&abort_flag));

    // The sandbox runtime must not be built inside the outer tokio block_on
    // context (a nested `block_on` panics); run it on a fresh thread exactly
    // like the in-process thread sandbox does.
    let pending_for_run = Arc::clone(&pending);
    let abort_for_run = Arc::clone(&abort_flag);
    // The sandbox grants JS `SANDBOX_JS_STACK_BYTES` of stack (run_script);
    // the OS thread reserves the same derived budget as the in-process thread
    // sandbox (`crate::plugins::codemode::sandbox_thread_stack_bytes`: 2x the JS stack + native
    // headroom), so deep recursion hits QuickJS's RangeError before the OS
    // stack overflows.
    let exit = match std::thread::Builder::new()
        .name("pir-codemode-worker-sandbox".to_owned())
        .stack_size(crate::plugins::codemode::sandbox_thread_stack_bytes())
        .spawn(move || {
            match tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
            {
                Ok(runtime) => runtime.block_on(run_script(init, pending_for_run, abort_for_run)),
                Err(error) => {
                    WorkerExit::Crash(format!("failed to start the sandbox worker: {error}"))
                }
            }
        }) {
        Ok(handle) => handle
            .join()
            .unwrap_or_else(|_| WorkerExit::Crash("sandbox worker thread panicked".to_owned())),
        Err(error) => WorkerExit::Crash(format!("failed to start the sandbox worker: {error}")),
    };

    match exit {
        WorkerExit::Done(done) => {
            let frame = WorkerEvent::Done {
                v: CODEMODE_WORKER_PROTOCOL_VERSION,
                ok: done.ok,
                value: done.value,
                name: done.name,
                error: done.error,
                head: done.head,
            };
            write_final_event(frame);
        }
        WorkerExit::Crash(message) => {
            let frame = WorkerEvent::Crash {
                v: CODEMODE_WORKER_PROTOCOL_VERSION,
                message,
            };
            write_final_event(frame);
        }
    }
    // Detach (do NOT join) the stdin reader: it blocks on EOF, and a host
    // that keeps stdin open after `done` — while waiting for our exit —
    // would deadlock the handshake. The thread dies with the process; any
    // late frames land in `pending`, which nothing reads after this point.
    drop(reader);
    Ok(())
}

/// Write the final frame of the run under the frame-size definition. An
/// over-cap final frame (a script return value or error text bigger than one
/// frame can carry — the return value and error text are not output-budget
/// items) is replaced by a small explicit failure `done` naming the boundary,
/// so the outcome reports a host-side limit error instead of the parent's
/// reader judging an over-cap line (which classified the run as a sandbox
/// crash).
pub(in crate::plugins::codemode) fn write_final_event(frame: WorkerEvent) {
    match checked_event_line(&frame) {
        Ok(Ok(line)) => {
            let _ = write_out_line(&line);
        }
        Ok(Err(bytes)) => {
            // The replacement is small by construction (the cap always
            // reserves the envelope margin), so its own check cannot trip.
            let failed = WorkerEvent::Done {
                v: CODEMODE_WORKER_PROTOCOL_VERSION,
                ok: false,
                value: None,
                name: None,
                error: None,
                head: Some(format!(
                    "Script sandbox failed: the script result exceeds the codemode worker frame limit ({bytes} bytes > {} bytes)",
                    crate::plugins::codemode::frame_line_cap()
                )),
            };
            let _ = write_event(&failed);
        }
        Err(_) => {}
    }
}

/// The stdin reader thread: routes `result` frames to their pending bridge
/// calls and flips the abort flag on `abort` frames. Unknown frames are
/// ignored (forward compatibility). On EOF every pending call is failed by
/// dropping its sender, so a dead host cannot hang the script forever.
pub(in crate::plugins::codemode) fn spawn_reader_thread(
    pending: PendingMap,
    abort_flag: Arc<AtomicBool>,
) -> std::thread::JoinHandle<()> {
    std::thread::spawn(move || {
        let stdin = std::io::stdin();
        let mut reader = std::io::BufReader::new(stdin.lock());
        let mut line = String::new();
        // The effective frame cap does not change during the run (it derives
        // from the environment inherited at spawn): compute once.
        let cap = crate::plugins::codemode::frame_line_cap();
        loop {
            line.clear();
            // Bounded read (see the frame-size definition): a line over the
            // effective cap is a host protocol failure — report the shared
            // over-limit verdict to the host (never a silent kill), flip the
            // abort flag so a running script stops, and fail every pending
            // call (the break below drops the senders).
            let read = reader.by_ref().take((cap + 1) as u64).read_line(&mut line);
            match read {
                Ok(0) | Err(_) => break,
                Ok(read) if read > cap => {
                    let _ = write_event(&WorkerEvent::Crash {
                        v: CODEMODE_WORKER_PROTOCOL_VERSION,
                        message: frame_size_limit_message(),
                    });
                    abort_flag.store(true, Ordering::Release);
                    break;
                }
                Ok(_) => {}
            }
            match decode_request(&line) {
                Ok(WorkerRequest::Result {
                    id,
                    ok,
                    value,
                    json,
                    error,
                    ..
                }) => {
                    let sender = pending
                        .lock()
                        .unwrap_or_else(PoisonError::into_inner)
                        .remove(&id);
                    if let Some(sender) = sender {
                        let _ = sender.send(ToolReply {
                            ok,
                            value,
                            json,
                            error,
                        });
                    }
                }
                Ok(WorkerRequest::Abort { .. }) => abort_flag.store(true, Ordering::Release),
                Ok(WorkerRequest::Init { .. }) => {}
                Err(_) => {}
            }
        }
        pending
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clear();
    })
}

/// Run one script end-to-end in the child: the same runtime assembly as the
/// thread sandbox's `execute_in_runtime`, with the tool bridge replaced by
/// the frame protocol and the abort signal replaced by the abort flag.
pub(in crate::plugins::codemode) async fn run_script(
    init: WorkerInit,
    pending: PendingMap,
    abort_flag: Arc<AtomicBool>,
) -> WorkerExit {
    use rquickjs::prelude::{Async as JsAsync, Func};
    use rquickjs::promise::MaybePromise;
    use rquickjs::{AsyncContext, AsyncRuntime};

    let deadline: Arc<StdMutex<Option<Instant>>> = Arc::default();
    let runtime = match AsyncRuntime::new() {
        Ok(runtime) => runtime,
        Err(error) => {
            return WorkerExit::Done(ScriptDone::failed(format!(
                "failed to start the codemode sandbox: {error}"
            )))
        }
    };
    // The JS stack budget the sandbox thread's OS stack is derived from
    // (`crate::plugins::codemode::sandbox_thread_stack_bytes`, spawned in `run_worker_main`): the
    // 1 MiB engine default RangeErrors far too early for real recursive
    // scripts.
    runtime
        .set_max_stack_size(crate::plugins::codemode::SANDBOX_JS_STACK_BYTES)
        .await;
    // Heap cap from the init frame (`codemode.sandboxMemoryMb` /
    // `PIR_CODEMODE_MEMORY_MB`, resolved by the parent — the child inherits
    // the parent's configuration instead of re-reading settings); the frame's
    // `None` (or an older frame without the field) leaves QuickJS uncapped.
    if let Some(memory_bytes) = init.memory_bytes {
        runtime.set_memory_limit(memory_bytes).await;
    }
    // Interrupt handler: aborts the JS job once the deadline passes OR the
    // parent delivered an abort frame (the reader thread flips the flag).
    {
        let deadline = Arc::clone(&deadline);
        let abort = Arc::clone(&abort_flag);
        let _ = runtime
            .set_interrupt_handler(Some(Box::new(move || {
                if abort.load(Ordering::Acquire) {
                    return true;
                }
                let guard = deadline.lock().unwrap_or_else(PoisonError::into_inner);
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
            return WorkerExit::Done(ScriptDone::failed(format!(
                "failed to start the codemode sandbox: {error}"
            )))
        }
    };

    let id_counter = Arc::new(AtomicU64::new(0));
    {
        let pending = Arc::clone(&pending);
        let id_counter = Arc::clone(&id_counter);
        let abort = Arc::clone(&abort_flag);
        let registered = ctx
            .async_with(async |js_ctx| {
                let globals = js_ctx.globals();
                // Registered as `__pir_hostOutput`: the prelude wraps it with
                // the output-cap accounting (see SANDBOX_PRELUDE); each item
                // streams to the parent as one output frame. The prelude
                // bounds every item by its ESCAPED frame size (the same
                // measure the frame definition counts), so an over-cap output
                // frame can only come from a tampered prelude: refuse the
                // frame (write_event enforces the definition) and stop the
                // script — the same tamper defense the parent's buffer
                // mirrors.
                let output_abort = Arc::clone(&abort);
                globals.set(
                    "__pir_hostOutput",
                    Func::from(move |kind: String, text: String| {
                        let kind = if kind == "console" { "console" } else { "text" };
                        let frame = WorkerEvent::Output {
                            v: CODEMODE_WORKER_PROTOCOL_VERSION,
                            kind: kind.to_owned(),
                            text,
                        };
                        if write_event(&frame).is_err() {
                            output_abort.store(true, Ordering::Release);
                        }
                    }),
                )?;
                // Host-configured output caps for the prelude's accounting.
                js_ctx.eval::<(), _>(format!(
                    "globalThis.__pir_maxOutputChars = {}; globalThis.__pir_maxOutputItems = {};",
                    init.max_output_chars, init.max_output_items
                ))?;
                // The single host capability: a tool call frame to the
                // parent, whose `result` reply is rebuilt into the exact
                // bridge-reply JSON the thread sandbox's prelude parses.
                globals.set(
                    "__pir_callTool",
                    Func::from(JsAsync(
                        move |_target: String, name: String, args_json: String| {
                            let pending = Arc::clone(&pending);
                            let id_counter = Arc::clone(&id_counter);
                            let abort = Arc::clone(&abort);
                            async move {
                                if name == "codemode" {
                                    return r#"{"error":"scripts must not start other scripts"}"#
                                        .to_owned();
                                }
                                if abort.load(Ordering::Acquire) {
                                    return r#"{"error":"aborted"}"#.to_owned();
                                }
                                let id = id_counter.fetch_add(1, Ordering::Relaxed) + 1;
                                let (tx, rx) = tokio::sync::oneshot::channel::<ToolReply>();
                                pending
                                    .lock()
                                    .unwrap_or_else(PoisonError::into_inner)
                                    .insert(id, tx);
                                let call = WorkerEvent::Call {
                                    v: CODEMODE_WORKER_PROTOCOL_VERSION,
                                    id,
                                    name: name.clone(),
                                    args: args_json,
                                };
                                let line = match checked_event_line(&call) {
                                    Ok(Ok(line)) => line,
                                    // Over-cap call frame (arguments bigger than
                                    // one frame can carry): refuse it BEFORE it
                                    // crosses the pipe and fail the call with an
                                    // explicit host-side error — the script sees
                                    // a regular tool-call rejection instead of
                                    // the run being torn down as a protocol
                                    // failure.
                                    Ok(Err(bytes)) => {
                                        pending
                                            .lock()
                                            .unwrap_or_else(PoisonError::into_inner)
                                            .remove(&id);
                                        return serde_json::to_string(&serde_json::json!({
                                            "ok": false,
                                            "error": frame_payload_limit_message(
                                                "tool call arguments",
                                                bytes,
                                            ),
                                        }))
                                        .unwrap_or_else(|_| {
                                            r#"{"error":"tool call rejected"}"#.to_owned()
                                        });
                                    }
                                    Err(_) => {
                                        pending
                                            .lock()
                                            .unwrap_or_else(PoisonError::into_inner)
                                            .remove(&id);
                                        return r#"{"error":"worker lost connection to the host"}"#
                                            .to_owned();
                                    }
                                };
                                if write_out_line(&line).is_err() {
                                    pending
                                        .lock()
                                        .unwrap_or_else(PoisonError::into_inner)
                                        .remove(&id);
                                    return r#"{"error":"worker lost connection to the host"}"#
                                        .to_owned();
                                }
                                let reply = match rx.await {
                                    Ok(reply) => reply,
                                    Err(_) => {
                                        return r#"{"error":"tool result channel dropped"}"#
                                            .to_owned()
                                    }
                                };
                                if reply.ok {
                                    serde_json::to_string(&serde_json::json!({
                                        "ok": true,
                                        "value": reply.value,
                                        "json": reply.json,
                                    }))
                                    .unwrap_or_else(|_| {
                                        r#"{"error":"tool result serialization failed"}"#.to_owned()
                                    })
                                } else {
                                    serde_json::to_string(&serde_json::json!({
                                        "ok": false,
                                        "error": reply
                                            .error
                                            .unwrap_or_else(|| format!("tool '{name}' failed")),
                                    }))
                                    .unwrap_or_else(|_| r#"{"error":"tool failed"}"#.to_owned())
                                }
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
                if let Some(allowed) = &init.allowed_tools {
                    let allowed = serde_json::to_string(allowed).unwrap_or_default();
                    js_ctx.eval::<(), _>(format!("globalThis.__pir_allowedTools = {allowed};"))?;
                }
                js_ctx.eval::<(), _>(SANDBOX_PRELUDE)?;
                Ok::<_, rquickjs::Error>(())
            })
            .await;
        if let Err(error) = registered {
            return WorkerExit::Done(ScriptDone::failed(format!(
                "failed to prepare the codemode sandbox: {error}"
            )));
        }
    }

    // Arm the interrupt deadline and eval the script under the timeout (the
    // deadline the parent resolved; the parent kill is the outer bound).
    let timeout = init.timeout;
    let started = Instant::now();
    *deadline.lock().unwrap_or_else(PoisonError::into_inner) = Some(started + timeout);
    let call = ctx.async_with(async |js_ctx| {
        let run: rquickjs::Function = js_ctx.globals().get("__pir_run")?;
        let result: MaybePromise = run.call((init.code,))?;
        result.into_future::<String>().await
    });
    let outcome = tokio::time::timeout(timeout, call).await;
    // Disarm regardless of outcome.
    *deadline.lock().unwrap_or_else(PoisonError::into_inner) = None;

    match outcome {
        Ok(Ok(reply_json)) => {
            recover(&ctx, &runtime).await;
            let parsed: JsonValue = serde_json::from_str(&reply_json).unwrap_or(JsonValue::Null);
            if parsed.get("ok").and_then(JsonValue::as_bool) == Some(true) {
                WorkerExit::Done(ScriptDone {
                    ok: true,
                    // `value` is absent for `exit()` / a bare `return`.
                    value: parsed
                        .get("value")
                        .and_then(JsonValue::as_str)
                        .map(str::to_owned),
                    name: None,
                    error: None,
                    head: None,
                })
            } else {
                // The parent classifies `{name, error}` into the upstream
                // error head, exactly like the thread sandbox's host side.
                WorkerExit::Done(ScriptDone {
                    ok: false,
                    value: None,
                    name: parsed
                        .get("name")
                        .and_then(JsonValue::as_str)
                        .map(str::to_owned),
                    error: Some(
                        parsed
                            .get("error")
                            .and_then(JsonValue::as_str)
                            .unwrap_or("unknown script error")
                            .to_owned(),
                    ),
                    head: None,
                })
            }
        }
        Ok(Err(js_error)) => {
            recover(&ctx, &runtime).await;
            WorkerExit::Done(ScriptDone::failed(format!(
                "script execution failed: {js_error}"
            )))
        }
        Err(_elapsed) => WorkerExit::Done(ScriptDone::failed(format!(
            "Script timed out: Execution timed out after {} ms",
            started.elapsed().as_millis()
        ))),
    }
}
