use super::*;

// ---------------------------------------------------------------------------
// Public entry points
// ---------------------------------------------------------------------------

/// M6 seam: read one line from `bytes` with the production reader and report
/// the outcome in a test-friendly form.
///
/// `Ok(Some(line))` for a decoded line, `Ok(None)` for a clean EOF, and the
/// error variant name otherwise. Exercising the REAL reader (not a copy) is
/// what pins the strict-UTF-8 contract.
#[doc(hidden)]
pub async fn read_json_line_for_test(bytes: &[u8]) -> Result<Option<String>, &'static str> {
    let mut reader = tokio::io::BufReader::new(bytes);
    match read_json_line(&mut reader, 1 << 20).await {
        Ok(line) => Ok(line),
        Err(LineReadError::Io(_)) => Err("io"),
        Err(LineReadError::InvalidUtf8) => Err("invalid-utf8"),
        Err(LineReadError::TooLong) => Err("too-long"),
    }
}

/// Why reading one JSON line stopped.
pub(super) enum LineReadError {
    /// Underlying I/O failure.
    Io(std::io::Error),
    /// The line's bytes are not valid UTF-8.
    ///
    /// M6: the decoder used to run `String::from_utf8_lossy`, silently
    /// substituting U+FFFD for every bad byte. A mangled frame then either
    /// parsed into something the peer never sent or produced a confusing JSON
    /// error pointing at a valid-looking character, so the operator could not
    /// tell corruption from a protocol mistake. This variant keeps the
    /// previous `lines()` contract (invalid UTF-8 fails the read) and names the
    /// real cause.
    InvalidUtf8,
    /// More than the configured limit of bytes arrived without a newline.
    TooLong,
}

/// Read one LF-delimited line, bounded: at most `limit` bytes may arrive
/// before the newline, so a peer streaming newline-free bytes cannot grow
/// the buffer without bound. Returns `Ok(None)` at a clean EOF; a final
/// unterminated line is returned like the previous `lines()` did. Buffered
/// reads (`fill_buf`) keep this O(total bytes), not byte-at-a-time.
pub(super) async fn read_json_line<R: tokio::io::AsyncBufRead + Unpin>(
    reader: &mut R,
    limit: usize,
) -> Result<Option<String>, LineReadError> {
    let decode = |bytes: Vec<u8>| {
        // M6: strict decoding. A lossy decode hid the corruption behind
        // replacement characters, which either changed the JSON meaning or
        // produced a parse error that pointed at a valid character.
        match String::from_utf8(bytes) {
            Ok(line) => Ok(Some(line)),
            Err(_) => Err(LineReadError::InvalidUtf8),
        }
    };
    let mut bytes: Vec<u8> = Vec::new();
    loop {
        let available = reader.fill_buf().await.map_err(LineReadError::Io)?;
        if available.is_empty() {
            // EOF: a partial final line is still delivered, an empty buffer
            // means the stream ended cleanly.
            return if bytes.is_empty() {
                Ok(None)
            } else {
                decode(bytes)
            };
        }
        match available.iter().position(|&byte| byte == b'\n') {
            Some(newline) => {
                if bytes.len() + newline > limit {
                    return Err(LineReadError::TooLong);
                }
                bytes.extend_from_slice(&available[..newline]);
                reader.consume(newline + 1);
                return decode(bytes);
            }
            None => {
                if bytes.len() + available.len() > limit {
                    return Err(LineReadError::TooLong);
                }
                bytes.extend_from_slice(available);
                let buffered = available.len();
                reader.consume(buffered);
            }
        }
    }
}

/// JSON-line RPC server over any async reader/writer pair (testable).
pub struct RpcServer {
    session_dir: PathBuf,
    factory: SessionFactory,
    /// The session the host attaches at startup (upstream `main.ts:950-952`
    /// hands `runRpcMode` the session the CLI already created/opened). `None`
    /// keeps the library-embedder behavior: no session until `attach`/`create`.
    startup_session: Option<crate::coding_agent::session_resolve::SessionPlan>,
    /// Force the PROCESS to exit once `serve` finishes, instead of letting
    /// the caller's tokio runtime shut down.
    ///
    /// Upstream's RPC host ends every path with `process.exit()`; pir's
    /// `serve` returns instead, which is right for embedders but not for the
    /// CLI: tokio's stdin reader is a blocking task parked inside
    /// `ReadFile`/`read(2)`, so dropping the runtime waits for a read that
    /// only completes when the client closes the pipe. A host-initiated exit —
    /// an idle `ctx.shutdown()` (#11599), a dead output writer, a startup
    /// attach error — would then hang until the client happened to close
    /// stdin. Set by the CLI entry points; `false` for library embedders.
    exit_process_when_done: bool,
}

impl RpcServer {
    /// Build a server rooted at `session_dir`, using `factory` to construct
    /// attached [`AgentSession`]s. No startup session is attached.
    pub fn new(session_dir: PathBuf, factory: SessionFactory) -> Self {
        Self {
            session_dir,
            factory,
            startup_session: None,
            exit_process_when_done: false,
        }
    }

    /// Make `serve` end the process instead of only returning (see
    /// [`Self::exit_process_when_done`]). The CLI's RPC entry points set this;
    /// a library embedder must not, or it would take the host process down.
    pub fn exit_process_when_done(mut self) -> Self {
        self.exit_process_when_done = true;
        self
    }

    /// Attach `plan`'s session BEFORE the first protocol line is read
    /// (upstream `main.ts:950-952` -> `modes/rpc/rpc-mode.ts:54-57`): the
    /// session the CLI selected with `--session`/`--resume`/`--fork`/
    /// `--session-id`, or the fresh session the CLI planned, is the attached
    /// session from the start. Clients no longer need a preliminary
    /// `attach`/`create`; an explicit `attach`/`create` still replaces it
    /// exactly as before.
    pub fn with_startup_session(
        mut self,
        plan: crate::coding_agent::session_resolve::SessionPlan,
    ) -> Self {
        self.startup_session = Some(plan);
        self
    }

    /// Serve the JSON-line protocol until `input` closes or the output writer
    /// dies.
    pub async fn serve<R, W>(&self, input: R, output: W) -> crate::Result<()>
    where
        R: tokio::io::AsyncRead + Unpin,
        W: tokio::io::AsyncWrite + Unpin + Send + 'static,
    {
        let result = self.serve_inner(input, output).await;
        if self.exit_process_when_done {
            // CLI process boundary (see [`Self::exit_process_when_done`]):
            // every teardown in `serve_inner` is done, so leave NOW instead of
            // returning into a runtime whose stdin reader is still parked in a
            // blocking read. The client kept the pipe open — exactly the case
            // an extension-requested exit must handle (`ctx.shutdown()`,
            // upstream #11599) — and `process.exit` is what upstream's RPC
            // `shutdown()` does. A closed consumer pipe (`pir rpc | head`)
            // stays the conventional quiet exit 0, as at the other CLI
            // boundaries.
            match &result {
                Ok(()) => std::process::exit(0),
                Err(error) if crate::coding_agent::output::is_broken_pipe_error(error) => {
                    std::process::exit(0);
                }
                Err(error) => {
                    // Same shape the binary's `Result` return produces.
                    eprintln!("Error: {error:?}");
                    std::process::exit(1);
                }
            }
        }
        result
    }

    pub(super) async fn serve_inner<R, W>(&self, input: R, output: W) -> crate::Result<()>
    where
        R: tokio::io::AsyncRead + Unpin,
        W: tokio::io::AsyncWrite + Unpin + Send + 'static,
    {
        let (tx, rx) = tokio::sync::mpsc::channel::<OutWire>(OUT_CHANNEL_CAPACITY);
        let (writer_alive_tx, mut writer_alive_rx) = tokio::sync::watch::channel(true);
        let (writer_stop_tx, writer_stop_rx) = tokio::sync::watch::channel(false);
        // Off the serving runtime's workers: a stalled client parks the
        // writer's write, not the stdin loop (see `spawn_writer_thread`).
        let mut writer = spawn_writer_thread(rx, output, writer_alive_tx, writer_stop_rx);
        let out = Out { tx: tx.clone() };
        drop(tx);

        // `Arc` so every input line can be dispatched on its own task (see
        // the loop below) while the UI poller keeps reading the session slot.
        let state = Arc::new(RpcServerState::new(
            self.session_dir.clone(),
            self.factory.clone(),
        ));
        // In-flight dispatched commands (see `MAX_CONCURRENT_COMMAND_DISPATCHES`).
        let running_commands = Arc::new(AtomicUsize::new(0));

        // Extension UI bridge: forward presentation-class extension
        // notifications (dialogs, title, editor, widgets, notify, status) as
        // `extension_ui_request` protocol lines. Replies arrive as
        // `extension_ui_response` frames dispatched in
        // `RpcServerState::dispatch`; an unanswered dialog resolves `null`
        // after the runtime's dialog TTL, so an unresponsive client degrades
        // instead of wedging the run.
        let ui_poller = {
            let session_slot = Arc::clone(&state.session);
            let out = out.clone();
            tokio::spawn(async move {
                // Adaptive cadence: 50 ms while dialogs/status updates flow,
                // doubling up to 500 ms while the queue stays empty (an idle
                // session must not take the global state lock 20x/s). A
                // drained notification snaps it back to the base.
                let mut interval = UI_POLL_INTERVAL;
                loop {
                    tokio::time::sleep(interval).await;
                    let session = session_slot
                        .read()
                        .unwrap_or_else(std::sync::PoisonError::into_inner)
                        .clone();
                    let Some(session) = session else {
                        // No attached session: keep checking, but slowly.
                        interval = ui_poll_interval(interval, false);
                        continue;
                    };
                    match drain_extension_ui_notifications(&session, &out).await {
                        Ok(found) => interval = ui_poll_interval(interval, found),
                        Err(()) => return,
                    }
                }
            })
        };

        // Idle `ctx.shutdown()` watcher (upstream #11599, fixed in #11746): an
        // extension can request a shutdown from a timer or promise
        // continuation while the session is idle — no command arrives and no
        // run settles, so neither the post-command check nor the
        // `agent_settled` observer would ever see it. Upstream's shutdown
        // handler schedules `setImmediate(checkShutdownRequested)` for exactly
        // that case (`rpc-mode.ts:364-368`); pir's notification queue is
        // pull-only, so this watcher is that tick.
        //
        // It only PEEKS, never consumes: the exit boundary owns the request,
        // and one raised while a run is streaming must stay latched for that
        // run's own settled observer. It also wakes only an IDLE host; a busy
        // one leaves the latch to the run boundary.
        let shutdown_watcher = {
            let session_slot = Arc::clone(&state.session);
            let shutdown_signal = Arc::clone(&state.shutdown_signal);
            let prompt_claim = Arc::clone(&state.prompt_claim);
            let storage_claim = Arc::clone(&state.storage_claim);
            tokio::spawn(async move {
                loop {
                    tokio::time::sleep(SHUTDOWN_IDLE_CHECK_INTERVAL).await;
                    let session = session_slot
                        .read()
                        .unwrap_or_else(std::sync::PoisonError::into_inner)
                        .clone();
                    let Some(session) = session else {
                        continue;
                    };
                    if prompt_claim.load(Ordering::SeqCst)
                        || storage_claim.load(Ordering::SeqCst)
                        || session.is_streaming()
                        || session.is_compacting()
                    {
                        continue;
                    }
                    let pending = session.shutdown_requested()
                        || session.extensions_handle().is_some_and(|runtime| {
                            runtime.has_notification(|notification| {
                                matches!(notification, Notification::ShutdownRequest)
                            })
                        });
                    if pending {
                        // One notification is enough: the serve loop either
                        // exits on it or finds a run that started meanwhile and
                        // leaves the request latched (the settled observer
                        // re-raises the signal).
                        shutdown_signal.notify_one();
                        return;
                    }
                }
            })
        };

        // Startup attach (upstream `runRpcMode(runtime)`): materialize the
        // CLI's session plan and build the attached session before the read
        // loop, so the very first command already sees it. A failure (stored
        // cwd gone, unreadable session, no model) ends the host like the
        // upstream runtime creation does.
        if let Some(plan) = &self.startup_session {
            let session = match open_startup_session(plan, &self.session_dir) {
                Ok(session) => session,
                Err(error) => {
                    ui_poller.abort();
                    shutdown_watcher.abort();
                    // The writer is a dedicated thread now: dropping the
                    // result receiver plus the `Out` senders closes its
                    // channel, so it drains and exits (no `JoinHandle`).
                    drop(writer);
                    return Err(error);
                }
            };
            match state.build_and_attach(session, &out) {
                Ok(Some((_, attached))) => {
                    // Upstream binds extensions (and so dispatches
                    // `session_start`) BEFORE the read loop
                    // (`rpc-mode.ts:338/397`): a handler's timer, tool or
                    // `ctx.shutdown()` is live from startup, not from the first
                    // prompt. See `dispatch_attach_session_start`.
                    RpcServerState::dispatch_attach_session_start(&attached).await;
                }
                Ok(None) => {}
                Err(error) => {
                    // A model-less build (for example the `cli`-only feature row,
                    // or a fresh install before `auth login`) can still serve the
                    // protocol: the client may `set_model`/`create` later. The RPC
                    // host must not exit on closed stdin just because no startup
                    // model exists. Every command that needs a session reports the
                    // same typed error through the normal dispatch path.
                    if error.contains("no model available") {
                        eprintln!("pir rpc: startup session deferred: {error}");
                    } else {
                        ui_poller.abort();
                        shutdown_watcher.abort();
                        // See above: dropping the result receiver and the senders
                        // ends the dedicated writer thread.
                        drop(writer);
                        return Err(anyhow::anyhow!(
                            "cannot attach the startup session: {error}"
                        ));
                    }
                }
            }
        }

        let mut input = BufReader::new(input);
        loop {
            let line = tokio::select! {
                // The writer died (output write failed): responses can no
                // longer reach the client. Stop serving instead of silently
                // dropping every future response and streaming events into a
                // closed pipe. (`changed` also resolves on sender drop —
                // treated the same, the writer is gone either way.)
                _ = writer_alive_rx.changed() => {
                    // A `BrokenPipe` writer death still ends serve with an
                    // error (see the writer drain below); only its duplicate
                    // stderr diagnostic is suppressed (`pir rpc | head`).
                    // Any other write failure keeps the diagnostic.
                    if !crate::coding_agent::output::stdout_is_broken() {
                        eprintln!("pir rpc: output writer closed; ending session");
                    }
                    break;
                }
                // `ctx.shutdown()`: the run in flight settled (or the idle
                // command answered), so leave through the normal teardown
                // below instead of waiting for another input line (upstream
                // `checkShutdownRequested`, rpc-mode.ts:746/789).
                _ = state.shutdown_signal.notified() => {
                    // The shutdown request is a LATCHING intent: whoever
                    // notified (the watcher peeking an idle request, the
                    // post-command check, or the `agent_settled` observer)
                    // may have consumed it already, so this arm must NOT
                    // simply defer when a run is still in flight — deferring
                    // here would drop the request forever (the run's observer
                    // fires `agent_settled` just BEFORE `prompt_claim` clears,
                    // so the first notification can land while
                    // `run_in_flight()` is still true).
                    //
                    // Instead, wait out the in-flight run and then leave
                    // through the normal teardown. The run task clears its
                    // claims itself, so this wait does not depend on the serve
                    // loop making progress. Bounded so a wedged run cannot
                    // hold the exit forever; the teardown below is bounded
                    // too (upstream's `checkShutdownRequested` waits for
                    // `session.isIdle` before exiting, rpc-mode.ts:750-759).
                    let mut waited = 0u32;
                    while state.run_in_flight() && waited < SHUTDOWN_IDLE_WAIT_MS {
                        tokio::time::sleep(Duration::from_millis(10)).await;
                        waited += 10;
                    }
                    if state.run_in_flight() {
                        eprintln!(
                            "pir rpc: shutdown requested but a run is still active; exiting anyway"
                        );
                    }
                    eprintln!("pir rpc: shutdown requested by an extension");
                    break;
                }
                read = read_json_line(&mut input, DEFAULT_MAX_LINE_LENGTH) => match read {
                    Ok(Some(line)) => line,
                    Ok(None) => break,
                    Err(LineReadError::Io(error)) => {
                        eprintln!("pir rpc: stdin read failed: {error}");
                        break;
                    }
                    Err(LineReadError::InvalidUtf8) => {
                        // M6: the bytes are not UTF-8, so there is no line to
                        // parse. Report it as a parse failure (upstream's
                        // "parse" command shape) and keep serving — the same
                        // treatment a malformed JSON line gets below, which is
                        // also why the connection is not torn down (the
                        // remaining bytes may still be readable frames).
                        eprintln!("pir rpc: stdin line is not valid UTF-8; ignoring it");
                        if out
                            .response(
                                None,
                                "parse",
                                Err("Failed to parse command: line is not valid UTF-8".to_owned()),
                            )
                            .await
                            .is_err()
                        {
                            eprintln!("pir rpc: output writer closed; ending session");
                            break;
                        }
                        continue;
                    }
                    Err(LineReadError::TooLong) => {
                        // An unterminated over-limit line cannot be skipped
                        // safely, so the connection is torn down: report it
                        // like a parse failure (upstream reports parse
                        // failures as responses with command "parse") and end
                        // the session, same as the dead-writer path.
                        eprintln!(
                            "pir rpc: stdin line exceeds the \
                             {DEFAULT_MAX_LINE_LENGTH}-byte limit; ending session"
                        );
                        if out
                            .response(
                                None,
                                "parse",
                                Err(format!(
                                    "Failed to parse command: line exceeds the \
                                     {DEFAULT_MAX_LINE_LENGTH}-byte limit"
                                )),
                            )
                            .await
                            .is_err()
                        {
                            eprintln!("pir rpc: output writer closed; ending session");
                        }
                        break;
                    }
                }
            };
            let line = line.strip_suffix('\r').unwrap_or(line.as_str());
            if line.trim().is_empty() {
                continue;
            }
            match serde_json::from_str::<Value>(line) {
                Ok(value) => {
                    // Concurrent dispatch, one task per input line (upstream
                    // `void handleInputLine(line)`, rpc-mode.ts:796-798): a
                    // long-running command — `bash`, `compact`, or an
                    // in-flight prompt — never blocks the read loop, so
                    // `abort`/`abort_bash`/`steer` are processed while it
                    // runs. Every response is correlated by its request id,
                    // and all protocol lines stay serialized through the one
                    // bounded `Out` channel. A dead writer still ends the
                    // session: it is detected by the `writer_alive` watch arm
                    // above (the writer task signals as soon as a write
                    // fails), so dropping the inline error here loses
                    // nothing.
                    //
                    // The task count is capped: a client that pipelines lines
                    // without draining responses would otherwise grow one task
                    // per line without bound. Past the cap the line is
                    // answered with a structured error (and the session keeps
                    // serving), never silently dropped.
                    // `create`/`attach` establish the session every later
                    // command needs. They are short and must be ordered ahead
                    // of a pipelined `prompt`; dispatching them concurrently
                    // let the prompt task run first and fail with "no
                    // attached session" (the client saw a correct response
                    // ordering only by luck). Long-running commands stay on
                    // the concurrent path below so abort/steer still work.
                    let command_type = value.get("type").and_then(Value::as_str);
                    if matches!(command_type, Some("create") | Some("attach")) {
                        if let Err(error) = state.dispatch(value, &out).await {
                            eprintln!("pir rpc: {error}");
                        }
                        continue;
                    }
                    let in_flight = running_commands.fetch_add(1, Ordering::SeqCst);
                    if !command_dispatch_admits(in_flight) {
                        running_commands.fetch_sub(1, Ordering::SeqCst);
                        let id = value.get("id").and_then(Value::as_str).map(str::to_owned);
                        let command = value
                            .get("type")
                            .and_then(Value::as_str)
                            .unwrap_or_default();
                        eprintln!(
                            "pir rpc: rejecting {command}: {in_flight} commands already in flight \
                             (limit {MAX_CONCURRENT_COMMAND_DISPATCHES})"
                        );
                        if let Err(error) = out.try_response(
                            id.as_deref(),
                            command,
                            Err(format!(
                                "too many commands in flight (limit \
                                 {MAX_CONCURRENT_COMMAND_DISPATCHES}); retry after a \
                                 running command settles"
                            )),
                        ) {
                            // The queue is full or the writer is gone. Do not
                            // block the read loop here: a closed writer is
                            // caught by the writer-alive arm on the next
                            // iteration, and a full queue is already applying
                            // the backpressure this rejection exists for.
                            eprintln!("pir rpc: dropping admission rejection: {error}");
                        }
                        continue;
                    }
                    let slot = DispatchSlot(Arc::clone(&running_commands));
                    let state = Arc::clone(&state);
                    let out = out.clone();
                    tokio::spawn(async move {
                        let _slot = slot;
                        if let Err(error) = state.dispatch(value, &out).await {
                            eprintln!("pir rpc: {error}");
                        }
                    });
                }
                // Upstream reports parse failures as responses with
                // command "parse".
                Err(error) => {
                    if out
                        .response(
                            None,
                            "parse",
                            Err(format!("Failed to parse command: {error}")),
                        )
                        .await
                        .is_err()
                    {
                        eprintln!("pir rpc: output writer closed; ending session");
                        break;
                    }
                }
            }
        }
        // The writer task drains the channel until every sender is gone;
        // `out` holds a clone (and so does the UI poller), so all of them
        // must be gone before awaiting it. Awaiting the aborted poller's
        // join handle guarantees its `Out` clone is dropped first, and
        // awaiting the writer also lets in-flight dispatch tasks flush their
        // responses: their `Out` clones keep the channel open until they
        // finish (stdin EOF does not cut a running command short).
        //
        // A piped batch may end stdin immediately after `create`/`prompt`
        // lines. Those long-running commands are dispatched on their own
        // tasks, so taking the session down here would make a queued prompt
        // run after the teardown and report "no attached session" (A33-F18).
        // Let every already-accepted dispatch task finish before the session
        // is detached. Bounded so a wedged command cannot hold EOF forever.
        let drain_deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(300);
        while running_commands.load(Ordering::SeqCst) > 0
            && tokio::time::Instant::now() < drain_deadline
        {
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
        // Detach and tear down the session FIRST: the session-event bridge's
        // forwarder thread (see `build_and_attach`) holds an `Out` clone that
        // is only released when the attached session — and its event
        // handlers — drop. Awaiting the writer before that would deadlock on
        // the forwarder. The teardown also runs the plugins' `on_shutdown`
        // hooks exactly once (upstream exit-time session teardown).
        let attached = state
            .session
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .take();
        // Close the session-event line channel before dropping the state: the
        // session object may stay alive through a detached background task,
        // but its subscriber now holds only a Weak sender.
        state.clear_session_event_sender();
        drop(state);
        if let Some(session) = attached {
            // BOUNDED teardown, mirroring the TUI worker ("a stuck plugin
            // cannot hang the exit", terminal.rs): a plugin `on_shutdown`
            // (MCP stdio teardown, an extension actor parked on a
            // dialog) that never returns must not wedge the process after the
            // client closed stdin. Measured: the two process-level rpc_commands
            // tests that run a prompt timed out here (wait_or_kill: "pir rpc
            // did not exit after stdin closed") while the no-prompt tests
            // exited fine — i.e. a run initializes something the teardown can
            // wait on forever.
            if tokio::time::timeout(std::time::Duration::from_secs(2), session.shutdown())
                .await
                .is_err()
            {
                eprintln!("pir rpc: session shutdown did not finish; exiting anyway");
            }
        }
        ui_poller.abort();
        shutdown_watcher.abort();
        // Writer drain (PIR-BIN-150): the old code waited up to 5 s for the
        // writer channel's senders to drop naturally. A prompt run's `Out`
        // clone (its `task_out`, held on a dedicated run thread) routinely
        // outlives the teardown, so that grace window ran FULL on every
        // post-prompt exit — measured 5.00 s of pure idle wait, while
        // `session.shutdown()` itself took 256 µs. A client closing stdin
        // after one prompt waited 6 s for EOF (pi: 0 s).
        //
        // Instead, queue a Barrier on the SAME channel the writer drains:
        // when it is answered, every response/event queued before teardown
        // has been written. Then stop the writer explicitly. This keeps the
        // flush guarantee (no normal line is lost) without waiting for a
        // sender that is only still alive because its thread is winding down.
        // The barrier answer is bounded so a stalled client cannot wedge the
        // exit; on timeout we stop the writer as the old 5 s path did.
        let (barrier_done, barrier_wait) = tokio::sync::oneshot::channel();
        let barrier_queued = matches!(
            tokio::time::timeout(
                WRITER_DRAIN_FLUSH,
                out.send_wire(OutWire::Barrier(barrier_done)),
            )
            .await,
            Ok(Ok(()))
        );
        if barrier_queued {
            let _ = tokio::time::timeout(WRITER_DRAIN_FLUSH, barrier_wait).await;
        }
        drop(out);
        let _ = ui_poller.await;
        let _ = shutdown_watcher.await;
        let _ = writer_stop_tx.send(true);
        match tokio::time::timeout(WRITER_DRAIN_FLUSH, &mut writer).await {
            // A dead output writer is an ERROR for the host, broken pipe
            // included: upstream's `runRpcMode` rejects when its stdout
            // stream fails, and answering `Ok` would hide a run (or a
            // response) that can no longer reach the client. Only the
            // diagnostic is quiet (the select arm checks `stdout_is_broken`);
            // the failure still propagates.
            Ok(Ok(writer_result)) => writer_result,
            Ok(Err(_)) => Err(anyhow::anyhow!(
                "rpc writer thread exited without reporting its result"
            )),
            Err(_elapsed) => {
                eprintln!("pir rpc: writer did not stop within the drain window; ending session");
                Ok(())
            }
        }
    }
}

/// Build the RPC host's resolved selection: core registry facts + the final
/// extension plan's builtin facts + the loaded runtime's on-disk tools.
/// `Ok(None)` when the request is empty (also skips the enumeration).
///
/// Resolution happens AFTER the extension runtime loaded, exactly like print
/// and the TUI resolve after their registries exist (D10): an on-disk
/// `--tools my_js_tool` must match, and the builtin facts come from the plan
/// the runtime carries into the session's plugin host. The shared resolver
/// emits the compiled-out-tool diagnostics to stderr here, before the
/// JSON-lines protocol starts, so stdout stays a clean protocol channel.
pub(super) fn resolve_rpc_tool_selection(
    request: &crate::coding_agent::tool_selection::ToolSelectionRequest,
    extension_plan: &[std::path::PathBuf],
    runtime: Option<&crate::extensions::ExtensionHandle>,
) -> crate::Result<Option<crate::coding_agent::ToolSelection>> {
    if !request.requested() {
        return Ok(None);
    }
    let mut core = crate::agent::tool_execution::ToolRegistry::new();
    crate::coding_agent::tools::register_core_tools(&mut core);
    let available = crate::coding_agent::tool_selection::host_available_tools(
        &core,
        crate::coding_agent::tool_selection::extension_plan_available_tools(extension_plan),
        runtime,
    );
    request.resolve(&available).map_err(anyhow::Error::msg)
}

/// CLI overrides the RPC host applies to every session its factory builds.
#[derive(Debug, Clone, Default)]
pub struct RpcOverrides {
    /// `--provider/--model/--thinking/--api-key/--models`.
    pub model: crate::coding_agent::overrides::CliModelOverrides,
    /// `--system-prompt` (already resolved to text).
    pub system_prompt: Option<String>,
    /// `--append-system-prompt` entries (already resolved to text).
    pub append_system_prompt: Vec<String>,
    /// `--name`: applied to each attached session storage.
    pub session_name: Option<String>,
    /// The session-storage directory the CLI resolved
    /// (`--session-dir` / `PI_CODING_AGENT_SESSION_DIR` / settings
    /// `sessionDir` / `PIR_SESSION_DIR`, first non-empty wins). The CLI's
    /// resolution is authoritative: re-reading `Config::from_env()` inside
    /// this host only sees `PIR_SESSION_DIR` and silently ignored the other
    /// three (PIR-BIN-026/038). `None` keeps the embedder behavior (re-read
    /// the environment).
    pub session_dir: Option<String>,
    /// The session plan the CLI resolved (`-c/-r/--session/--session-id/
    /// --fork/--no-session`). The host attaches its session at startup
    /// (upstream `main.ts:950-952`); `None` keeps the library-embedder
    /// behavior of attaching only on `attach`/`create`.
    pub startup_session: Option<crate::coding_agent::session_resolve::SessionPlan>,
    /// `--skill` CLI paths, discovered into every session this host builds.
    pub skill_paths: Vec<std::path::PathBuf>,
    /// `--prompt-template` CLI paths, same contract as [`Self::skill_paths`].
    pub prompt_template_paths: Vec<std::path::PathBuf>,
    /// `--no-skills`: drop settings/default/package skill roots (CLI paths
    /// still load). The session's installed set is also exactly what
    /// `get_commands` advertises, so a disabled resource is never a ghost
    /// command.
    pub no_skills: bool,
    /// `--no-prompt-templates`: the prompt-template twin of
    /// [`Self::no_skills`].
    pub no_prompt_templates: bool,
}

/// Default session factory: drives real providers from pi configuration.
///
/// The extension runtime (when configured) is shared by every session the
/// RPC host attaches; `session_start` is dispatched per session by the
/// [`AgentSession`] facade. `tool_selection` is the host-resolved global
/// selection (`--tools` / `--exclude-tools` / `--no-tools` /
/// `--no-builtin-tools` / settings `defaultTools`); it is cloned per factory
/// invocation because one factory serves every attached session.
pub(super) fn default_session_factory(
    session: Option<SessionManager>,
    extensions: Option<crate::extensions::ExtensionHandle>,
    tool_selection: Option<crate::coding_agent::ToolSelection>,
    overrides: &RpcOverrides,
    max_turns: usize,
) -> crate::Result<Arc<AgentSession>> {
    // The full model environment so a CLI `--model/--provider` can select any
    // available model (built-in catalog included), like print and the TUI.
    let environment = crate::ai::providers::load_pi_environment(None)?;
    // A resumed/attached branch continues on its recorded model/thinking
    // unless the CLI chose one (PIR-BIN-032; upstream createAgentSession on
    // attach).
    let recorded_selection = session
        .as_ref()
        .map(crate::session_manager::recorded_settings::recorded_session_settings);
    let mut model_overrides = overrides.model.clone();
    if model_overrides.provider.is_none() && model_overrides.model.is_none() {
        if let Some((provider, model)) = recorded_selection
            .as_ref()
            .and_then(|recorded| recorded.model.clone())
        {
            model_overrides.provider = Some(provider);
            model_overrides.model = Some(model);
        }
    }
    if model_overrides.thinking.is_none() {
        model_overrides.thinking = recorded_selection
            .as_ref()
            .and_then(|recorded| recorded.thinking);
    }
    let selection = crate::coding_agent::overrides::resolve_model(
        &model_overrides,
        &environment.models,
        &environment.api_keys,
        &environment.settings,
    )?;
    for diagnostic in &selection.diagnostics {
        eprintln!("Warning: {diagnostic}");
    }
    let mut tools = crate::agent::tool_execution::ToolRegistry::new();
    crate::coding_agent::tools::register_core_tools(&mut tools);
    let provider_registry = Arc::new(environment.registry.clone());
    // Remote catalog overlays (upstream model-runtime `withRemoteCatalog`):
    // background ETag revalidation, delayed first hop, PI_OFFLINE-gated.
    // No-runtime spawns degrade to a 0-count inside the install helper.
    crate::ai::providers::install_remote_catalog_overlays(&provider_registry);
    let mut session = session;
    if let (Some(session), Some(name)) = (session.as_mut(), overrides.session_name.as_deref()) {
        session.set_session_name(Some(name))?;
    }
    // A session's prompt context follows the session's own cwd, not the host
    // process's (upstream `options.cwd ?? sessionManager.getCwd()`, sdk.ts:192);
    // no attached manager keeps the process-cwd fallback (`AgentSession`'s
    // `config.cwd` fallback in build.rs).
    let session_cwd = session
        .as_ref()
        .map(|manager| std::path::PathBuf::from(manager.cwd()));
    // PIR-BIN-028: resolve the settings `compaction` block (upstream
    // `SettingsManager.getCompactionSettings`, per-model override included)
    // instead of the built-in defaults — the hard-coded
    // `CompactionConfig::default()` here made every non-print host ignore
    // `settings.compaction`, so a keep-recent window that covered the whole
    // transcript rejected a manual `/compact` with "nothing to compact
    // (session too small)" where upstream compacts.
    let compaction_config = crate::agent_session::settings_compaction_config(
        &environment.settings,
        &crate::agent_session::threshold_model_for(&provider_registry, &selection.model),
    );
    let agent_session = AgentSession::new_arc(crate::agent_session::AgentSessionConfig {
        provider_registry,
        model: selection.model,
        api_key: selection.api_key,
        thinking: selection.thinking,
        tools,
        session,
        compaction: compaction_config,
        // The non-interactive turn cap (`Config::max_turns`, default 1000,
        // `PIR_MAX_TURNS` override): one turn is one model request, not one
        // tool call. The old hard-coded 100 cut off a 100-tool prompt that
        // emits one call per assistant message before its final answer.
        max_turns,
        performance: environment
            .settings
            .performance
            .clone()
            .unwrap_or_default()
            .with_env_profile(),
        system_prompt: None,
        cwd: session_cwd.clone(),
        event_stream: None,
        extensions,
        tool_selection,
        phone_child: None,
    });
    // PIR-BIN-175: keep the host settings so a live model switch re-resolves
    // the per-model compaction override.
    agent_session.set_compaction_settings(environment.settings.clone());
    if !selection.scoped_models.is_empty() {
        agent_session.set_scoped_models(selection.scoped_models);
    }
    // SYSTEM.md / APPEND_SYSTEM.md discovery with print's exact precedence
    // (print.rs:3315-3337): `--system-prompt` wins, then the
    // `PIR_SYSTEM_PROMPT_FILE` env file, then a discovered SYSTEM.md as the
    // preamble override; discovered APPEND_SYSTEM.md entries precede the
    // `--append-system-prompt` entries. Project-level files are trust-gated
    // like every other project-scoped discovery.
    let discovery_cwd = session_cwd.unwrap_or_else(|| {
        std::env::current_dir().unwrap_or_else(|_| std::path::PathBuf::from("."))
    });
    let agent_dir = crate::coding_agent::context::agent_dir();
    let resolved_prompt = crate::coding_agent::overrides::resolve_prompt_overrides(
        &discovery_cwd,
        &agent_dir,
        crate::config::trust::resolve_cwd_trust(&discovery_cwd, &agent_dir),
        overrides.system_prompt.clone(),
        overrides.append_system_prompt.clone(),
    )?;
    agent_session.apply_prompt_overrides(resolved_prompt.preamble, resolved_prompt.append);
    // Install the SAME discovered resource set the session exposes to
    // `/skill:` / `/template` expansion. Before this, RPC sessions held an
    // empty set while `get_commands` re-discovered the defaults: a client was
    // offered `/skill:*` and template commands that could never expand, and
    // `--no-skills`/`--no-prompt-templates` did not affect the advertised
    // list. One discovery, one source for both the command list and dispatch.
    let resources = crate::coding_agent::resources::DiscoveredResources::discover(
        &crate::coding_agent::resources::ResourceDiscoveryOptions {
            cwd: &discovery_cwd,
            agent_dir: &agent_dir,
            project_trusted: crate::config::trust::resolve_cwd_trust(&discovery_cwd, &agent_dir),
            cli_skill_paths: &overrides.skill_paths,
            cli_prompt_paths: &overrides.prompt_template_paths,
            no_skills: overrides.no_skills,
            no_prompt_templates: overrides.no_prompt_templates,
        },
    );
    for diagnostic in &resources.diagnostics {
        eprintln!("Warning: {diagnostic}");
    }
    agent_session.set_prompt_resources_shared(resources.skills, resources.prompt_templates);
    Ok(agent_session)
}

/// [`run_rpc_with_options`] plus the pre-Q60 no-selection / no-override defaults.
///
/// Library embedders keep calling this; the CLI passes a request and overrides
/// through [`run_rpc_with_options`] directly.
pub async fn run_rpc(extension_paths: &[std::path::PathBuf]) -> crate::Result<()> {
    run_rpc_with_options(
        extension_paths,
        crate::coding_agent::tool_selection::ToolSelectionRequest::default(),
        RpcOverrides::default(),
    )
    .await
}

/// Run the RPC loop with a tool selection and the CLI's model/credential/prompt
/// overrides applied to every session this host builds.
///
/// See [`default_session_factory`] for how the selection is resolved against
/// the final extension plan and the runtime's on-disk tools.
pub async fn run_rpc_with_options(
    extension_paths: &[std::path::PathBuf],
    tool_selection_request: crate::coding_agent::tool_selection::ToolSelectionRequest,
    overrides: RpcOverrides,
) -> crate::Result<()> {
    let config = Config::from_env();
    // The session factory owns the live registry, but extensions load before
    // any session exists. Resolve the catalog once here (the same
    // `load_pi_config` the factory calls) so factories that resolve a model
    // synchronously during load see it. A configuration error is NOT fatal
    // here: the factory reports it per session exactly as before, and the
    // loader simply keeps the empty-catalog behavior.
    let model_catalog = crate::ai::providers::load_pi_config()
        .ok()
        .flatten()
        .map(|configured| crate::agent_session::ModelCatalog::from_registry(&configured.registry));
    let extensions = crate::agent_session::load_extension_runtime_with_catalog(
        extension_paths,
        crate::extensions::ExtensionConfig {
            mode: "rpc".to_string(),
            // Extension UI requests are bridged to the RPC client as
            // `extension_ui_request` protocol lines (upstream rpc-mode.ts).
            // A client that never answers does not wedge the run: the
            // pending dialog resolves `null` after the runtime's dialog TTL.
            has_ui: true,
            ..Default::default()
        },
        model_catalog.as_ref(),
    )
    .await;
    let tool_selection = resolve_rpc_tool_selection(
        &tool_selection_request,
        extension_paths,
        extensions.as_ref(),
    )?;
    let overrides = Arc::new(overrides);
    let startup_session = overrides.startup_session.clone();
    // Resolved once at host startup: every session this factory builds gets
    // the same non-interactive turn cap.
    let max_turns = config.max_turns;
    // The CLI's resolved session directory wins; the env re-read is only the
    // embedder fallback (PIR-BIN-026/038).
    let session_dir = overrides
        .session_dir
        .clone()
        .unwrap_or_else(|| config.session_dir.clone());
    let factory: SessionFactory = Arc::new(move |session| {
        default_session_factory(
            session,
            extensions.clone(),
            tool_selection.clone(),
            overrides.as_ref(),
            max_turns,
        )
    });
    let mut server = RpcServer::new(PathBuf::from(session_dir), factory).exit_process_when_done();
    if let Some(plan) = startup_session {
        server = server.with_startup_session(plan);
    }
    match server.serve(tokio::io::stdin(), tokio::io::stdout()).await {
        // `RpcServer::serve` reports a dead output writer as the error it is;
        // at the PROCESS boundary a closed stdout pipe (`pir rpc | head`) is
        // the conventional consumer-went-away exit 0, exactly like the print
        // hosts (`output::exit_stdout_error`). The API result stays an error
        // for embedders that need to observe it.
        Err(error) if crate::coding_agent::output::is_broken_pipe_error(&error) => Ok(()),
        result => result,
    }
}

/// Parse a queue-drain mode from the wire (`"all"` / `"one-at-a-time"`,
/// upstream kebab-case spelling). A missing or invalid `mode` is a command
/// error.
pub(super) fn parse_queue_mode<M: serde::de::DeserializeOwned>(value: &Value) -> Result<M, String> {
    let mode = value
        .get("mode")
        .ok_or("the command requires a 'mode' field")?;
    serde_json::from_value(mode.clone()).map_err(|error| format!("invalid 'mode' value: {error}"))
}
