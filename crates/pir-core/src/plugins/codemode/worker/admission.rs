use super::*;

// ---------------------------------------------------------------------------
// Live-worker admission (upstream `MAX_CONCURRENT_CODEMODE_WORKERS`)
// ---------------------------------------------------------------------------

/// Upstream `DEFAULT_MAX_CODEMODE_WORKERS` (execute.ts:58): how many live
/// codemode workers may run in the whole process at once when
/// `PI_CODEMODE_MAX_WORKERS` is unset or not a positive integer.
pub const MAX_CONCURRENT_LIVE_WORKERS: usize = 2;

/// `PI_CODEMODE_MAX_WORKERS` if it is a positive integer, otherwise
/// [`MAX_CONCURRENT_LIVE_WORKERS`] (upstream `maxCodemodeWorkers`,
/// execute.ts:60-62: zero, a negative or a junk value falls back to the
/// default). Read on every admission like upstream, so a host that sets the
/// variable at runtime changes the cap. The value is clamped to
/// [`tokio::sync::Semaphore::MAX_PERMITS`] so an absurd number cannot make
/// the semaphore constructor panic.
pub fn max_concurrent_live_workers() -> usize {
    std::env::var("PI_CODEMODE_MAX_WORKERS")
        .ok()
        .and_then(|value| value.trim().parse::<usize>().ok())
        .filter(|workers| *workers > 0)
        .map_or(MAX_CONCURRENT_LIVE_WORKERS, |workers| {
            workers.min(tokio::sync::Semaphore::MAX_PERMITS)
        })
}

/// The capacity the admission semaphore currently carries (stored by the
/// `LazyLock` initializer, then maintained by [`reconcile_live_worker_cap`]).
pub(in crate::plugins::codemode) static APPLIED_LIVE_WORKER_CAP: std::sync::atomic::AtomicUsize =
    std::sync::atomic::AtomicUsize::new(0);

/// The process-global admission slots for live codemode worker executions.
///
/// One semaphore for the whole process (not one per session/host): the cap
/// bounds real worker processes, which are process-global resources. A
/// `LazyLock` because the value must exist before any runtime does (the
/// worker CLI subcommand and test binaries have no host to thread it
/// through); its capacity is then reconciled with the current
/// `PI_CODEMODE_MAX_WORKERS` on every call, mirroring upstream's read-per-call
/// `maxCodemodeWorkers()`.
pub(in crate::plugins::codemode) fn live_worker_admission() -> &'static Arc<tokio::sync::Semaphore>
{
    static ADMISSION: std::sync::LazyLock<Arc<tokio::sync::Semaphore>> =
        std::sync::LazyLock::new(|| {
            let workers = max_concurrent_live_workers();
            APPLIED_LIVE_WORKER_CAP.store(workers, Ordering::Release);
            Arc::new(tokio::sync::Semaphore::new(workers))
        });
    reconcile_live_worker_cap(&ADMISSION);
    &ADMISSION
}

/// Reconcile the global semaphore's capacity with the current
/// `PI_CODEMODE_MAX_WORKERS` value: grow instantly with `add_permits`, shrink
/// by forgetting only the permits that are currently FREE (tokio's
/// `forget_permits`) — a worker that is already running always keeps its
/// slot, and the smaller cap takes effect as slots free up. The
/// compare-exchange keeps concurrent admissions from applying one delta
/// twice.
pub(in crate::plugins::codemode) fn reconcile_live_worker_cap(semaphore: &tokio::sync::Semaphore) {
    loop {
        let applied = APPLIED_LIVE_WORKER_CAP.load(Ordering::Acquire);
        let target = max_concurrent_live_workers();
        if applied == target {
            return;
        }
        if target > applied {
            if APPLIED_LIVE_WORKER_CAP
                .compare_exchange(applied, target, Ordering::AcqRel, Ordering::Acquire)
                .is_ok()
            {
                semaphore.add_permits(target - applied);
                return;
            }
            continue;
        }
        let forgotten = semaphore.forget_permits(applied - target);
        let effective = applied - forgotten;
        if APPLIED_LIVE_WORKER_CAP
            .compare_exchange(applied, effective, Ordering::AcqRel, Ordering::Acquire)
            .is_ok()
        {
            return;
        }
    }
}

/// The admission semaphore as an owned handle (`available_permits()` reports
/// the slots not currently held). Public for the admission tests.
pub fn live_worker_admission_handle() -> Arc<tokio::sync::Semaphore> {
    Arc::clone(live_worker_admission())
}

/// Acquire one live-worker slot, waiting while all slots are held (upstream
/// `acquireWorker` throws at the cap; queueing is pir's deliberate port — a
/// third script waits for a slot instead of failing, and the caller's abort
/// signal cancels the wait).
///
/// The returned OWNED permit IS the slot: dropping it releases the slot on
/// every exit path — normal return, early `?`/`return`, an unwind from a
/// panic, and cancellation of the future holding it. There is no hand-written
/// release path that an exit could miss.
///
/// `None` means `signal` was already aborted, or fired while queued — or the
/// semaphore was closed (which nothing in pir does: the slot source is a
/// process-global `LazyLock` that is never `close()`d, so that arm is
/// unreachable in practice). In every `None` case NO worker was spawned and no
/// script ran, so the caller treats it as "aborted before execution" and must
/// not fall back to another engine.
///
/// The closed-semaphore arm is expressed as `Option` rather than a panicking
/// unwrap: production code may not panic outside the `source_hygiene`
/// allowlist, and a total function here costs one branch that the compiler
/// folds into the already-present `Option` return.
pub async fn acquire_live_worker_slot(
    signal: Option<&AbortSignal>,
) -> Option<tokio::sync::OwnedSemaphorePermit> {
    if signal.is_some_and(|signal| signal.is_aborted()) {
        return None;
    }
    // One Arc clone per acquire; the permit is `'static`/owned so it can be
    // held across the whole worker lifetime without borrowing the static.
    let acquire = live_worker_admission_handle().acquire_owned();
    let permit = match signal {
        Some(signal) => tokio::select! {
            permit = acquire => permit,
            _ = signal.cancelled() => return None,
        },
        None => acquire.await,
    };
    permit.ok()
}

/// Run `code` in a dedicated worker **process** (upstream host.ts +
/// worker.ts): spawn `<current_exe> __codemode-worker`, hand it the script
/// and budgets, stream output/call frames back, execute tool calls through
/// the nested executor, and enforce abort/timeout with frame + kill.
///
/// Returns `None` when the worker process is unavailable (fall back to the
/// in-process thread sandbox); see the module doc for the exact fallback
/// window.
///
/// A live worker process holds one admission slot (upstream
/// `MAX_CONCURRENT_CODEMODE_WORKERS`; the cap is
/// [`max_concurrent_live_workers`] — 2 unless `PI_CODEMODE_MAX_WORKERS` says
/// otherwise). The slot is taken
/// after the fallback gates above, so a run that cannot use the worker
/// process keeps the thread fallback's pre-admission semantics (no slot, no
/// queueing); it is held until the worker is reaped and its tool tasks
/// settle.
pub(in crate::plugins::codemode) async fn run_in_worker_process(
    code: &str,
    allowed_tools: Option<&[String]>,
    executor: NestedToolExecutor,
    signal: Option<AbortSignal>,
    limits: SandboxLimits,
) -> Option<ScriptOutcome> {
    if !worker_mode_enabled() {
        return None;
    }
    match WORKER_EXE_SUPPORT.load(Ordering::Relaxed) {
        EXE_OK => {}
        EXE_UNAVAILABLE => return None,
        _ => {}
    }
    let exe = match std::env::current_exe() {
        Ok(exe) => exe,
        Err(error) => {
            mark_worker_unavailable(&format!("current_exe failed: {error}"));
            return None;
        }
    };

    // Live-worker admission (see the module doc): the owned permit IS the
    // slot guard for this worker's whole lifetime — spawn, handshake,
    // protocol loop, kill/reap and the tool-task drain. Every exit path
    // (success, error, timeout, abort), a panic during the run, and
    // cancellation of this future drop the guard and free the slot.
    let _live_worker_slot = match acquire_live_worker_slot(signal.as_ref()).await {
        Some(slot) => slot,
        // Aborted while queued (or — unreachable in practice — the slot
        // source was closed): no worker was spawned and no script ran, so do
        // NOT fall back to the thread sandbox (a cancelled run must not
        // execute). The head matches the sandbox's aborted-run shape.
        None => {
            return Some(ScriptOutcome {
                ok: false,
                output: String::new(),
                error_head: Some("script execution failed: Execution aborted".to_owned()),
            })
        }
    };

    let mut command = tokio::process::Command::new(&exe);
    command
        .arg(WORKER_SUBCOMMAND)
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::null())
        // Lifecycle safety: if this future is dropped before the explicit
        // teardown below runs (caller cancellation), the `Child` drop kills
        // the worker instead of orphaning it — an orphan loses the protocol
        // bridge and would keep running until its own deadline. The explicit
        // exit paths are unaffected: they `start_kill()` + `wait()` first,
        // after which the drop-time kill is a no-op. The worker runs only
        // the QuickJS VM in-process (tool calls execute parent-side; it
        // spawns no descendants), so killing the direct child is complete.
        .kill_on_drop(true);
    #[cfg(windows)]
    {
        // CREATE_NO_WINDOW: the worker is a headless helper; never flash a
        // console window for it.
        command.creation_flags(0x0800_0000);
    }
    let mut child = match command.spawn() {
        Ok(child) => child,
        Err(error) => {
            let permanent = matches!(
                error.kind(),
                std::io::ErrorKind::NotFound
                    | std::io::ErrorKind::PermissionDenied
                    | std::io::ErrorKind::Unsupported
            );
            if permanent {
                mark_worker_unavailable(&format!("spawn failed: {error}"));
            } else {
                note_worker_transient_failure(&format!("spawn failed: {error}"));
            }
            return None;
        }
    };

    let (stdin, stdout) = match (child.stdin.take(), child.stdout.take()) {
        (Some(stdin), Some(stdout)) => (stdin, stdout),
        _ => {
            let _ = child.start_kill();
            mark_worker_unavailable("worker stdio pipes were not captured");
            return None;
        }
    };
    let stdin_writer: Arc<tokio::sync::Mutex<tokio::process::ChildStdin>> =
        Arc::new(tokio::sync::Mutex::new(stdin));
    let stdout = tokio::io::BufReader::new(stdout);
    // One persistent, BOUNDED frame reader for the handshake AND the event
    // loop: the adapter owns the partial-line buffer (a dropped read cannot
    // lose a half frame) and refuses a half-line once it reaches the frame
    // cap, so a foreign child cannot make the parent buffer unboundedly.
    let mut event_lines = BoundedLines::new(stdout, crate::plugins::codemode::frame_line_cap());

    // Init frame (the script + budgets; nothing else crosses the bridge).
    // `write_request` enforces the frame-size definition before writing: an
    // over-cap init frame (a script source bigger than one frame can carry,
    // escaped) is refused here and falls back to the thread sandbox with the
    // explicit size error logged — this happens BEFORE any script side
    // effect, so the fallback re-run is safe (same window as a spawn or
    // handshake failure).
    // The worker-process path always runs with a deadline (the builtin
    // `codemode` tool's face); the extension sandbox route, which may have
    // none, never reaches this function.
    let timeout = limits
        .timeout
        .unwrap_or(crate::plugins::codemode::SANDBOX_TIMEOUT);
    let init = WorkerRequest::Init {
        v: CODEMODE_WORKER_PROTOCOL_VERSION,
        code: code.to_owned(),
        allowed_tools: allowed_tools.map(|names| names.to_vec()),
        max_output_chars: limits.max_output_chars,
        max_output_items: limits.max_output_items,
        timeout_ms: u64::try_from(timeout.as_millis()).unwrap_or(u64::MAX),
        memory_bytes: limits.memory_bytes.map(|bytes| bytes as u64),
    };
    if let Err(error) = write_request(&mut *stdin_writer.lock().await, &init).await {
        let _ = child.start_kill();
        // Do NOT memoize this as an exe-capability verdict: the common cause is
        // an over-cap init frame (this script's source), not a worker that
        // cannot speak the protocol. Poisoning `WORKER_EXE_SUPPORT` here would
        // permanently downgrade every later codemode run in the process after
        // one large script. Fall back for this run only; a later small script
        // may still use the worker.
        tracing::warn!(
            target: "codemode",
            %error,
            "codemode worker init frame could not be written; falling back to the in-process sandbox for this run"
        );
        return None;
    }

    // Handshake: the first event must be `ready` with a matching version,
    // bounded by READY_TIMEOUT. Every failure here happens BEFORE the script
    // could execute any tool call (the parent executes those), so falling
    // back to the thread sandbox cannot duplicate side effects.
    let handshake =
        tokio::time::timeout(READY_TIMEOUT, read_event_line_bounded(&mut event_lines)).await;
    let ready_line = match handshake {
        Err(_) => {
            let _ = child.start_kill();
            note_worker_transient_failure("worker handshake timed out");
            return None;
        }
        Ok(Err(error)) => {
            let _ = child.start_kill();
            note_worker_transient_failure(&format!("failed to read the worker handshake: {error}"));
            return None;
        }
        Ok(Ok(None)) => {
            let _ = child.start_kill();
            note_worker_transient_failure("worker exited before the handshake");
            return None;
        }
        Ok(Ok(Some(line))) => line,
    };
    match decode_event(&ready_line) {
        Ok(WorkerEvent::Ready { v }) if v == CODEMODE_WORKER_PROTOCOL_VERSION => {
            WORKER_EXE_SUPPORT.store(EXE_OK, Ordering::Relaxed);
            reset_worker_transient_failures();
        }
        Ok(_) => {
            let _ = child.start_kill();
            mark_worker_unavailable("unexpected first worker frame");
            return None;
        }
        Err(error) => {
            let _ = child.start_kill();
            mark_worker_unavailable(&error);
            return None;
        }
    }

    // Parent-side output accounting: identical OutputBuffer/caps semantics as
    // the thread sandbox (the prelude counts; the buffer enforces).
    let buffer = Arc::new(StdMutex::new(OutputBuffer::new(
        limits.max_output_chars,
        limits.max_output_items,
    )));
    let started = Instant::now();
    let deadline = started + timeout;
    let deadline_tokio = tokio::time::Instant::from(deadline);
    let mut abort_deadline: Option<tokio::time::Instant> = None;
    // The abort waiter is a real future (`AbortSignal` is a
    // `CancellationToken`): a cancellation wakes the protocol loop
    // immediately instead of at a 25 ms poll tick. A run without a signal
    // waits forever, which disables the branch exactly like the old tick did.
    let abort = async {
        match signal.as_ref() {
            Some(signal) => signal.cancelled().await,
            None => std::future::pending::<()>().await,
        }
    };
    tokio::pin!(abort);

    // In-flight tool-call task handles (see ToolTaskSet): collected so the
    // teardown after the loop can cancel/await them on EVERY exit path.
    let tool_tasks: ToolTaskSet = Arc::default();

    let exit: WorkerRunExit = loop {
        let grace_tokio = abort_deadline.unwrap_or(deadline_tokio);
        tokio::select! {
            line = read_event_line_bounded(&mut event_lines) => {
                match line {
                    Ok(Some(line)) => match decode_event(&line) {
                        Ok(WorkerEvent::Output { kind, text, .. }) => {
                            buffer
                                .lock()
                                .unwrap_or_else(PoisonError::into_inner)
                                .push(if kind == "console" { "console" } else { "text" }, text);
                        }
                        Ok(WorkerEvent::Call { id, name, args, .. }) => {
                            // Whitelist enforcement (worker-process mode; the
                            // mirror of the thread bridge's check — upstream
                            // host.ts never hands the worker a tool outside
                            // the filtered table, pir enforces at the parent
                            // frame handler instead): a `call` frame naming
                            // a tool outside Init.allowed_tools is answered
                            // with a tool-failure result instead of being
                            // executed. The `codemode` hard reject below
                            // stays unconditional.
                            if crate::plugins::codemode::allowlist_rejects(allowed_tools, &name) {
                                let reply = WorkerRequest::Result {
                                    v: CODEMODE_WORKER_PROTOCOL_VERSION,
                                    id,
                                    ok: false,
                                    value: String::new(),
                                    json: false,
                                    error: Some(crate::plugins::codemode::allowlist_error_text(&name)),
                                };
                                let mut stdin = stdin_writer.lock().await;
                                if let Err(write_error) = write_request(&mut stdin, &reply).await {
                                    tracing::warn!(
                                        target: "codemode",
                                        "failed to deliver the allowlist rejection to the codemode worker: {write_error}"
                                    );
                                }
                                continue;
                            }
                            // The tool executes in the parent (upstream
                            // host.ts handles the worker's `call`); the
                            // nested executor runs on THIS runtime, so the
                            // call is spawned as a plain task and its reply
                            // frame written when it settles.
                            //
                            // Bounded fan-out: prune finished handles, then
                            // refuse further calls once the in-flight cap
                            // is reached — the bridge waits for each reply,
                            // so a worker this deep in queued calls is
                            // misbehaving. Torn down as a protocol error.
                            {
                                let mut pending = tool_tasks
                                    .lock()
                                    .unwrap_or_else(PoisonError::into_inner);
                                pending.retain(|handle| !handle.is_finished());
                                if pending.len() >= MAX_IN_FLIGHT_TOOL_TASKS {
                                    drop(pending);
                                    let _ = child.start_kill();
                                    break WorkerRunExit::Protocol(format!(
                                        "codemode worker exceeded the in-flight tool-call limit ({MAX_IN_FLIGHT_TOOL_TASKS})"
                                    ));
                                }
                            }
                            let executor = executor.clone();
                            let signal = signal.clone();
                            let stdin_writer = Arc::clone(&stdin_writer);
                            let handle = tokio::spawn(async move {
                                let (ok, value, json, error) =
                                    if name == "codemode" {
                                        (false, String::new(), false,
                                         Some("scripts must not start other scripts".to_owned()))
                                    } else if signal
                                        .as_ref()
                                        .is_some_and(|signal| signal.is_aborted())
                                    {
                                        (false, String::new(), false, Some("aborted".to_owned()))
                                    } else {
                                        let args: JsonValue =
                                            serde_json::from_str(&args).unwrap_or(JsonValue::Null);
                                        let outcome = executor.execute(&name, args).await;
                                        if outcome.is_error {
                                            (false, String::new(), false, Some(outcome.result.content))
                                        } else {
                                            let structured =
                                                outcome.result.structured_content.is_some();
                                            let value = if structured {
                                                serde_json::to_string(
                                                    &outcome.result.structured_content.unwrap_or_default(),
                                                )
                                                .unwrap_or_default()
                                            } else {
                                                outcome.result.content
                                            };
                                            (true, value, structured, None)
                                        }
                                    };
                                let reply_line =
                                    checked_result_reply(id, ok, value, json, error);
                                let mut stdin = stdin_writer.lock().await;
                                let write_result = match reply_line {
                                    Ok(line) => write_request_line(&mut stdin, &line).await,
                                    Err(error) => Err(error),
                                };
                                if let Err(write_error) = write_result {
                                    tracing::warn!(
                                        target: "codemode",
                                        "failed to deliver a tool result to the codemode worker: {write_error}"
                                    );
                                }
                            });
                            tool_tasks
                                .lock()
                                .unwrap_or_else(PoisonError::into_inner)
                                .push(handle);
                        }
                        Ok(WorkerEvent::Done { ok, value, name, error, head, .. }) => {
                            break WorkerRunExit::Done { ok, value, name, error, head };
                        }
                        Ok(WorkerEvent::Crash { message, .. }) => {
                            break WorkerRunExit::Crash(message);
                        }
                        Ok(WorkerEvent::Ready { .. }) => {}
                        Err(decode_error) => {
                            let _ = child.start_kill();
                            break WorkerRunExit::Protocol(decode_error);
                        }
                    },
                    Ok(None) => {
                        break WorkerRunExit::Protocol(
                            "worker exited before reporting a result".to_owned(),
                        );
                    }
                    Err(error) => {
                        break WorkerRunExit::Protocol(format!(
                            "failed to read the worker protocol stream: {error}"
                        ));
                    }
                }
            }
            _ = tokio::time::sleep_until(deadline_tokio) => {
                // Hard deadline: kill the worker (the strong-kill bound that
                // matches the thread sandbox's outer tokio deadline).
                let _ = child.start_kill();
                break WorkerRunExit::TimedOut(started.elapsed());
            }
            _ = &mut abort, if abort_deadline.is_none() => {
                // Cancellation: deliver the abort frame; the child's
                // interrupt handler stops the script and reports its own
                // `done` (thread-sandbox error semantics), bounded by the
                // grace period below.
                abort_deadline = Some(tokio::time::Instant::now() + ABORT_GRACE);
                let abort = WorkerRequest::Abort {
                    v: CODEMODE_WORKER_PROTOCOL_VERSION,
                };
                let mut stdin = stdin_writer.lock().await;
                if let Err(write_error) = write_request(&mut stdin, &abort).await {
                    tracing::warn!(
                        target: "codemode",
                        "failed to deliver the abort frame to the codemode worker: {write_error}"
                    );
                }
            }
            _ = tokio::time::sleep_until(grace_tokio), if abort_deadline.is_some() => {
                let _ = child.start_kill();
                break WorkerRunExit::AbortGraceExpired;
            }
        }
    };

    // The run is over: make sure the worker process is gone (killing an
    // already-exited child is a no-op) and reap it.
    let _ = child.start_kill();
    let _ = child.wait().await;

    // Cancellation sweep (see ToolTaskSet): the script's hard deadline
    // includes its tool calls, so NO exit path may leave a spawned tool task
    // running in the background. With the worker dead, settle what is still
    // in flight — cancelling first unless the worker reported its own `done`
    // (where every call should already be answered; defensive wait only).
    let graceful = matches!(exit, WorkerRunExit::Done { .. });
    settle_tool_tasks(&tool_tasks, graceful).await;

    let (ok, error_head, return_value) = match exit {
        WorkerRunExit::Done {
            ok: true, value, ..
        } => (true, None, value),
        WorkerRunExit::Done {
            head: Some(head), ..
        } => (false, Some(head), None),
        WorkerRunExit::Done { name, error, .. } => {
            // Upstream error head (formatError): `${name}: ${message}`, with
            // the name defaulting to "Error" for thrown non-Error values.
            let message = error.unwrap_or_else(|| "unknown script error".to_owned());
            let head = match name {
                Some(name) if !name.is_empty() => format!("{name}: {message}"),
                _ => format!("Error: {message}"),
            };
            (false, Some(head), None)
        }
        WorkerRunExit::Crash(message) => (
            false,
            Some(format!("Script sandbox failed: {message}")),
            None,
        ),
        WorkerRunExit::TimedOut(elapsed) => (
            false,
            Some(format!(
                "Script timed out: Execution timed out after {} ms",
                elapsed.as_millis()
            )),
            None,
        ),
        WorkerRunExit::AbortGraceExpired => (
            false,
            Some(
                "Script sandbox failed: sandbox worker did not stop after the abort signal"
                    .to_owned(),
            ),
            None,
        ),
        WorkerRunExit::Protocol(message) => (
            false,
            Some(format!("Script sandbox failed: {message}")),
            None,
        ),
    };
    let (items, over_limit) = buffer.lock().unwrap_or_else(PoisonError::into_inner).take();
    // Host-side output-cap enforcement (defense in depth against a tampered
    // prelude wrapper): past the caps the script fails like upstream's
    // `done()` error path. The buffer refused items past the cap, so the
    // buffered output stays bounded; the items accepted before the cap are
    // kept (a failed script keeps its partial output).
    let (ok, error_head) = if over_limit {
        (
            false,
            Some(format!(
                "RangeError: {}",
                crate::plugins::codemode::output_limit_error(
                    limits.max_output_chars,
                    limits.max_output_items
                )
            )),
        )
    } else {
        (ok, error_head)
    };
    Some(assemble_script_outcome(
        ok,
        error_head,
        return_value,
        items,
        limits,
    ))
}
