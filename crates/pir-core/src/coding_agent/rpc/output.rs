use super::*;

// ---------------------------------------------------------------------------
// Output plumbing
// ---------------------------------------------------------------------------

/// One queued protocol line: either a `Value` the writer serializes with the
/// stack-safe iterative writer (a response can carry a session tree nested one
/// level per entry), or already-rendered JSON text.
///
/// The event bridges render their line straight from the borrowed event
/// (`PIR-BIN-099`): the wire bytes are identical to
/// `write_value_iteratively(&to_json_event(event))` — the borrowed view is
/// byte-identical to `serde_json::to_string(&to_json_event(event))` and the
/// iterative writer to `serde_json::to_string` — and the intermediate `Value`
/// (one full copy of the tool-result payload per event) never exists.
pub(super) enum OutWire {
    Value(Value),
    Text(String),
    /// A sequencing marker, never written: the writer task answers it with
    /// `done` once every line queued before it has been written. Session
    /// events reach the writer through `line_tx` and a forwarder thread, so
    /// "the session is idle" and "its `agent_settled` is on the wire" are
    /// different moments; `abort` waits out the second one by queueing this
    /// marker on the SAME bridge the event travels (posting it to the writer
    /// directly races the forwarder, which still holds the line).
    Barrier(tokio::sync::oneshot::Sender<()>),
}

/// Handle to the stdout writer. All protocol lines are serialized through one
/// writer task behind a bounded channel (backpressure: senders await, so a
/// stalled client slows the run instead of growing memory without limit).
#[derive(Clone)]
pub(super) struct Out {
    pub(super) tx: tokio::sync::mpsc::Sender<OutWire>,
}

impl Out {
    /// Queue one protocol line, awaiting channel capacity (backpressure).
    /// Returns `Err` when the writer task is gone (the output side died or
    /// was closed): the caller must stop serving instead of silently
    /// dropping responses into a dead channel.
    pub(super) async fn send(&self, value: Value) -> Result<(), String> {
        self.send_wire(OutWire::Value(value)).await
    }

    /// [`Out::send`] for an already-rendered JSON line (`OutWire::Text`).
    pub(super) async fn send_wire(&self, wire: OutWire) -> Result<(), String> {
        self.tx
            .send(wire)
            .await
            .map_err(|_| "rpc output writer is closed".to_owned())
    }

    pub(super) async fn response(
        &self,
        id: Option<&str>,
        command: &str,
        result: CommandOutcome,
    ) -> Result<(), String> {
        self.send(response_value(id, command, result)).await
    }

    /// [`Out::response`] without waiting for queue capacity: used by the
    /// serve loop's admission rejection, where blocking the read loop on a
    /// full output queue would be worse than dropping the rejection (the
    /// writer-alive watch arm still ends the session if the writer is gone).
    pub(super) fn try_response(
        &self,
        id: Option<&str>,
        command: &str,
        result: CommandOutcome,
    ) -> Result<(), String> {
        self.tx
            .try_send(OutWire::Value(response_value(id, command, result)))
            .map_err(|error| match error {
                tokio::sync::mpsc::error::TrySendError::Full(_) => {
                    "rpc output queue is full".to_owned()
                }
                tokio::sync::mpsc::error::TrySendError::Closed(_) => {
                    "rpc output writer is closed".to_owned()
                }
            })
    }
}

/// The protocol line for one agent-loop event: rendered straight from the
/// borrowed event (`PIR-BIN-099`).
///
/// Falls back to the `Value` path when the borrowed view cannot render — a
/// serialization of in-memory events cannot realistically fail, and the
/// fallback keeps the previous behavior byte for byte if it ever does.
pub(super) fn agent_event_wire(event: &crate::agent::agent_loop::AgentEvent) -> OutWire {
    match crate::coding_agent::json::to_json_event_line(event) {
        Ok(line) => OutWire::Text(line),
        Err(_) => OutWire::Value(crate::coding_agent::json::to_json_event(event)),
    }
}

/// The protocol line for one session event (`PIR-BIN-099`); see
/// [`agent_event_wire`] for the fallback.
pub(super) fn session_event_wire(event: &crate::agent_session::SessionEvent) -> OutWire {
    match crate::agent_session::to_session_event_line(event) {
        Ok(line) => OutWire::Text(line),
        Err(_) => OutWire::Value(crate::coding_agent::json::to_session_event_json(event)),
    }
}

/// The wire object of one response line (`type: "response"` + correlation id
/// + success/data or error).
pub(super) fn response_value(id: Option<&str>, command: &str, result: CommandOutcome) -> Value {
    response_value_with(id, Some(json!(command)), result)
}

/// [`response_value`] with the `command` field already shaped for the wire.
///
/// The unknown-command path needs this: upstream echoes the client's raw
/// `type` value (`rpc-mode.ts:722-724`), so a non-string `type` must reach the
/// response as that value rather than as the empty string the dispatch used
/// for matching.
pub(super) fn response_value_with(
    id: Option<&str>,
    command: Option<Value>,
    result: CommandOutcome,
) -> Value {
    let mut object = Map::new();
    object.insert("type".into(), json!("response"));
    // Omitted when the client sent no `type` at all: upstream's response is
    // typed by its `command` field, so it has none to send
    // (`rpc-mode.ts:722-724` answers a bare `{"id":"b"}` with no `command`).
    if let Some(command) = command {
        object.insert("command".into(), command);
    }
    if let Some(id) = id {
        object.insert("id".into(), json!(id));
    }
    match result {
        CommandOutcome::Ok(data) => {
            object.insert("success".into(), json!(true));
            if let Some(data) = data {
                object.insert("data".into(), data);
            }
        }
        CommandOutcome::Err(error) => {
            object.insert("success".into(), json!(false));
            object.insert("error".into(), json!(error));
        }
    }
    Value::Object(object)
}

/// Result of dispatching one command.
pub(super) type CommandOutcome = Result<Option<Value>, String>;

/// The `command` field for an unknown-command response, shaped the way
/// upstream's response is (`rpc-mode.ts:722-724`):
///
/// * a present `type` is passed through with its own JSON type and text — a
///   string stays `"bogus"`, a number stays `123`, `null` stays `null`;
/// * a MISSING `type` yields `None`, i.e. no `command` field at all, which is
///   what upstream sends for a bare `{"id":"b"}` (its template literal still
///   renders `undefined`, but only in the error message).
///
/// The dispatch's match arm already knows the string form (`""` for anything
/// else), so `fallback` is only the `command` value for the `Err` message.
pub(super) fn unknown_command_wire(raw_type: Option<&Value>, fallback: &str) -> Option<Value> {
    match raw_type {
        Some(value) => Some(value.clone()),
        None if fallback.is_empty() => None,
        None => Some(Value::String(fallback.to_owned())),
    }
}

/// The model-facing message for a command this RPC surface does not know.
/// Upstream builds it from the same raw value (`Unknown command: ${type}`), so
/// a non-string or missing `type` names what was actually sent
/// (`Unknown command: 123`, `Unknown command: undefined`).
pub(super) fn unknown_command_message(echoed: Option<&Value>) -> String {
    match echoed {
        Some(Value::String(text)) => format!("Unknown command: {text}"),
        Some(other) => format!("Unknown command: {other}"),
        None => "Unknown command: undefined".to_owned(),
    }
}

/// Serialize a session tree WITHOUT recursing over its nesting depth.
///
/// `SessionManager::tree` returns a chain nested one `TreeNode` per entry, so
/// the derived `serde` serialization (and the chain's recursive `Drop`) grows
/// with the SESSION LENGTH: a long linear session overflows the calling
/// thread's stack (measured: a ~1400-entry fixture crashed a 2 MiB test
/// thread; a Windows main thread has less headroom still). This walks the tree
/// with an explicit worklist and reassembles the SAME JSON (`children` is the
/// only field touched; every node's other fields are still serialized by
/// serde). Consuming the tree by value also dismantles the chain as it goes,
/// so no nested chain is ever dropped recursively.
pub(super) fn tree_to_value(tree: Vec<crate::session_manager::TreeNode>) -> Value {
    enum Work {
        // Boxed: `TreeNode` dwarfs the `Finish` payload (clippy's
        // `large_enum_variant`), and the worklist holds one per pending node.
        Node(Box<crate::session_manager::TreeNode>),
        Finish { node: Value, children: usize },
    }
    let mut work: Vec<Work> = tree
        .into_iter()
        .rev()
        .map(|node| Work::Node(Box::new(node)))
        .collect();
    let mut done: Vec<Value> = Vec::new();
    while let Some(item) = work.pop() {
        match item {
            Work::Node(node) => {
                let mut node = *node;
                let children = std::mem::take(&mut node.children);
                let value = serde_json::to_value(&node).unwrap_or(Value::Null);
                if children.is_empty() {
                    done.push(value);
                } else {
                    work.push(Work::Finish {
                        node: value,
                        children: children.len(),
                    });
                    // Reversed so the first child is processed (and pushed
                    // into `done`) first.
                    work.extend(
                        children
                            .into_iter()
                            .rev()
                            .map(|child| Work::Node(Box::new(child))),
                    );
                }
            }
            Work::Finish { mut node, children } => {
                let split = done.len().saturating_sub(children);
                let kids = done.split_off(split);
                if let Some(object) = node.as_object_mut() {
                    object.insert("children".to_owned(), Value::Array(kids));
                }
                done.push(node);
            }
        }
    }
    Value::Array(done)
}

/// Widen a tail-first session (only a byte/entry capped window resident,
/// `SessionManager::open_paged`) to its full resident transcript before an RPC
/// read that reports the WHOLE session: `get_entries`, `get_tree`,
/// `get_messages`, `get_fork_messages`, `get_session_stats`, `get_state` and
/// `compact`. Without this a paged session would answer a client with only its
/// newest window — a silently truncated history. A no-op (and free) for a
/// session that already holds everything, including every session `attach`
/// opened fully because it fit the page caps.
pub(super) async fn ensure_full_session(session: &AgentSession) -> Result<(), String> {
    let Some(handle) = session.session_manager() else {
        return Ok(());
    };
    let mut manager = handle.lock().await;
    crate::coding_agent::session_resolve::ensure_full_transcript(&mut manager)
        .map(|_| ())
        .map_err(|error| format!("cannot read the full session: {error}"))
}

/// Whether an extension asked `session` to exit (`ctx.shutdown`): the
/// session-level latch (recorded when the session consumer drained
/// `Notification::ShutdownRequest`) OR a request still sitting in the
/// extension runtime's queue (not yet drained by the consumer — e.g. one
/// raised by an `agent_settled` handler right before the boundary check).
/// One-shot: a `true` consumes the request, so the host exits exactly once.
pub(super) fn take_session_shutdown_request(session: &AgentSession) -> bool {
    if session.take_shutdown_request() {
        return true;
    }
    let Some(runtime) = session.extensions_handle() else {
        return false;
    };
    !runtime
        .take_notifications(|notification| matches!(notification, Notification::ShutdownRequest))
        .is_empty()
}

/// Drops a deep `Value` iteratively even when an early `?` in the writer path
/// returns (the normal drop glue would recurse once per session-tree level).
pub(super) struct IterativeValue(Option<Value>);

impl Drop for IterativeValue {
    fn drop(&mut self) {
        if let Some(value) = self.0.take() {
            crate::session_manager::json_depth::drop_value_iteratively(value);
        }
    }
}

pub(super) async fn writer_task<W>(
    mut rx: tokio::sync::mpsc::Receiver<OutWire>,
    mut output: W,
    writer_alive: tokio::sync::watch::Sender<bool>,
    mut stop: tokio::sync::watch::Receiver<bool>,
) -> crate::Result<()>
where
    W: tokio::io::AsyncWrite + Unpin,
{
    let result = async {
        loop {
            let wire = tokio::select! {
                // Teardown bound: a sender leaked by a task/session handler
                // must not keep this thread (and its output handle) alive
                // forever. The serve loop signals this only AFTER the drain
                // window, so healthy queued lines are still flushed first.
                _ = stop.changed() => break,
                wire = rx.recv() => match wire {
                    Some(wire) => wire,
                    None => break,
                },
            };
            // Iterative text (byte-identical) instead of `serde_json::to_vec`:
            // a response can carry a session tree nested one level per entry
            // (`get_tree`), and serde_json's serializer recurses one frame per
            // level. The guard tears the value down iteratively on every path,
            // including a broken-pipe `?` return. An event bridge's
            // pre-rendered `Text` (PIR-BIN-099) is written as-is: the borrowed
            // wire view was already pinned byte-identical to the text this
            // writer would have produced from the `Value`.
            let text = match wire {
                OutWire::Text(text) => text,
                // A barrier writes nothing; it only reports that every line
                // queued ahead of it has already been written. This arm is a
                // `continue` rather than a value so the marker never reaches
                // the client as a line.
                OutWire::Barrier(done) => {
                    let _ = done.send(());
                    continue;
                }
                OutWire::Value(value) => {
                    let value = IterativeValue(Some(value));
                    let Some(payload) = value.0.as_ref() else {
                        continue;
                    };
                    crate::session_manager::json_depth::write_value_iteratively(payload)
                }
            };
            let mut line = text.into_bytes();
            line.push(b'\n');
            // A closed client pipe is an expected shutdown, not a writer
            // failure: remember it so the serve loop can exit quietly (and
            // skip the "writer closed" diagnostic) instead of surfacing an
            // error through the `Result` main path.
            if let Err(error) = output.write_all(&line).await {
                if crate::coding_agent::output::is_broken_pipe(&error) {
                    crate::coding_agent::output::mark_stdout_broken();
                }
                return Err(error.into());
            }
            if let Err(error) = output.flush().await {
                if crate::coding_agent::output::is_broken_pipe(&error) {
                    crate::coding_agent::output::mark_stdout_broken();
                }
                return Err(error.into());
            }
        }
        Ok(())
    }
    .await;
    // Signal the serve loop that the writer is gone (output write failure):
    // a run still streaming must not continue into a closed pipe unnoticed.
    let _ = writer_alive.send(false);
    result
}

/// Start the stdout writer on its own OS thread with a dedicated
/// current-thread runtime and return the channel that reports its result.
///
/// The writer's `write_all` waits on the client: a client that stops reading
/// parks the future until the OS pipe drains. On the serving runtime that
/// would occupy one worker — on a 1-core device the ONLY worker — and the
/// stdin loop (and with it `abort`, teardown, and even serving the next
/// command) could never be polled again. The dedicated thread keeps the
/// write's backpressure on the writer alone. `tokio::spawn` is what this
/// replaces; `spawn_blocking` would be wrong too, because it would occupy a
/// blocking-pool slot for as long as a stalled client holds the pipe.
pub(super) fn spawn_writer_thread<W>(
    rx: tokio::sync::mpsc::Receiver<OutWire>,
    output: W,
    writer_alive: tokio::sync::watch::Sender<bool>,
    stop: tokio::sync::watch::Receiver<bool>,
) -> tokio::sync::oneshot::Receiver<crate::Result<()>>
where
    W: tokio::io::AsyncWrite + Unpin + Send + 'static,
{
    let (done_tx, done_rx) = tokio::sync::oneshot::channel();
    let spawned = std::thread::Builder::new()
        .name("pir-rpc-writer".to_owned())
        .spawn(move || {
            let result = match tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
            {
                Ok(runtime) => runtime.block_on(writer_task(rx, output, writer_alive, stop)),
                Err(error) => Err(anyhow::anyhow!("rpc writer runtime failed: {error}")),
            };
            let _ = done_tx.send(result);
        });
    if let Err(error) = spawned {
        // The closure (and with it the receiver) was dropped, so the channel
        // closes and the serve loop takes the dead-writer path; report the
        // spawn failure like a writer error.
        eprintln!("pir rpc: output writer thread failed: {error}");
    }
    done_rx
}

/// Run one prompt run on its own thread with a dedicated current-thread
/// runtime (never `spawn_blocking`: a run blocked on a stalled client would
/// hold a blocking-pool slot for its whole duration).
///
/// The run's event handler applies backpressure by blocking on the bounded
/// stdout bridge. If the run lived on a worker of the serving runtime, that
/// block would park the worker — on a 1-core device the only one — and the
/// stdin loop could no longer dispatch `abort` or notice teardown. A dedicated
/// thread confines the backpressure to the run.
///
/// `on_failure` runs when the future can never be polled (thread spawn or
/// runtime build failure). The prompt path uses it to write the request's
/// error frame; the alternative is a client waiting forever for a terminal
/// event that was never going to arrive.
/// One-shot failure action shared by the two exclusive spawn-failure paths.
pub(super) type OneShotFailure = Arc<Mutex<Option<Box<dyn FnOnce() + Send>>>>;

pub(super) fn spawn_prompt_run(
    future: impl std::future::Future<Output = ()> + Send + 'static,
    on_failure: impl FnOnce() + Send + 'static,
) {
    // One-shot: a failed `spawn` and a failed runtime build are mutually
    // exclusive, and the slot lets both paths own the action.
    let on_failure: OneShotFailure = Arc::new(Mutex::new(Some(Box::new(on_failure))));
    let take_failure = {
        let on_failure = std::sync::Arc::clone(&on_failure);
        move || {
            if let Some(action) = on_failure
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .take()
            {
                action();
            }
        }
    };
    let task_failure = take_failure.clone();
    let spawned = std::thread::Builder::new()
        .name("pir-rpc-run".to_owned())
        // The prompt future nests the agent loop, tool scheduler and streaming
        // adapters; the 2 MiB default is not enough in debug builds (observed
        // as a stack overflow on the second prompt). Match the test harness's
        // RUST_MIN_STACK budget instead of leaving the production host with a
        // smaller stack than `cargo test`.
        .stack_size(8 * 1024 * 1024)
        .spawn(move || {
            match tokio::runtime::Builder::new_current_thread()
                .max_blocking_threads(crate::env_daemon::tokio_max_blocking_threads())
                .enable_all()
                .build()
            {
                Ok(runtime) => runtime.block_on(future),
                Err(error) => {
                    eprintln!("pir rpc: prompt runtime failed: {error}");
                    task_failure();
                }
            }
        });
    if let Err(error) = spawned {
        eprintln!("pir rpc: prompt run thread failed: {error}");
        take_failure();
    }
}
