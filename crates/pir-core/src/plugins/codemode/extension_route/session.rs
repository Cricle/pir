use super::*;

/// One call awaiting the JS side's answer.
pub(in crate::plugins::codemode) struct PendingCall {
    pub(in crate::plugins::codemode) reply: tokio::sync::oneshot::Sender<ToolCallReply>,
    /// Index into the run's call records (tools only).
    pub(in crate::plugins::codemode) record: Option<usize>,
}

/// Bound of the host→JS event queue of one sandbox run, in EVENTS.
///
/// Every queued event is one JSON line; a `call` line carries the call's
/// arguments, so 256 queued events is "a few hundred in-flight tool calls" —
/// more than a script's `Promise.all` wave normally produces, and the point
/// where a consumer that stopped polling must stop the producer instead of the
/// producer retaining the run's whole log. The call producer is the sandbox
/// thread and the consumer is the extension runtime thread (the JS
/// `codemodePoll` loop), so a full queue PARKS the producer: the sandbox's
/// tool call waits, exactly like a synchronous host call in Node, and the
/// queue never grows past the bound. `idle` notifications are coalesced first
/// (they supersede each other — the JS `onIdle(seq, issued)` only needs the
/// newest ordinals — so replacing an older one costs a `continue` and no
/// wait). Lifecycle events (`started`, `done`) bypass the bound: the JS loop
/// cannot settle a run without seeing `done`, and there is at most one of
/// each, so the bypass cannot grow the queue.
pub(in crate::plugins::codemode) const MAX_SANDBOX_EVENTS: usize = 256;

/// How long a producer parks on a full event queue before giving up and
/// dropping the event (with a diagnostic). Only a consumer that stopped
/// draining can hit this; the run's own abort/timeout then settles the run.
pub(in crate::plugins::codemode) const EVENT_ROOM_TIMEOUT: std::time::Duration =
    std::time::Duration::from_secs(30);

/// The host→JS event queue with its bound, coalescing and drop accounting.
#[derive(Default)]
pub(in crate::plugins::codemode) struct EventQueue {
    pub(in crate::plugins::codemode) queue: std::collections::VecDeque<String>,
    /// `idle` notifications replaced by a newer one (not a loss: they are
    /// superseding progress notices).
    pub(in crate::plugins::codemode) coalesced: u64,
    /// Events dropped because a full queue never drained in time.
    pub(in crate::plugins::codemode) dropped: u64,
}

impl EventQueue {
    /// Drop the oldest queued `idle` event, if any (see [`MAX_SANDBOX_EVENTS`]).
    pub(in crate::plugins::codemode) fn coalesce_idle(&mut self) -> bool {
        if let Some(position) = self.queue.iter().position(|line| is_idle_event(line)) {
            self.queue.remove(position);
            self.coalesced = self.coalesced.saturating_add(1);
            return true;
        }
        false
    }

    pub(in crate::plugins::codemode) fn push(&mut self, line: String) {
        self.queue.push_back(line);
    }
}

/// One extension sandbox run: the host↔JS message queue, the pending calls,
/// the run's abort flag and its progress counters.
pub(in crate::plugins::codemode) struct SandboxSession {
    pub(in crate::plugins::codemode) mode: SandboxRunMode,
    pub(in crate::plugins::codemode) events: StdMutex<EventQueue>,
    /// Parks a producer whose event did not fit ([`MAX_SANDBOX_EVENTS`]);
    /// signalled by every consumer pop.
    pub(in crate::plugins::codemode) events_space: std::sync::Condvar,
    pub(in crate::plugins::codemode) notify: tokio::sync::Notify,
    pub(in crate::plugins::codemode) pending: StdMutex<std::collections::HashMap<u64, PendingCall>>,
    pub(in crate::plugins::codemode) next_call_id: std::sync::atomic::AtomicU64,
    pub(in crate::plugins::codemode) calls: Arc<StdMutex<Vec<ScriptCallRecord>>>,
    pub(in crate::plugins::codemode) progress: Arc<RunProgress>,
    pub(in crate::plugins::codemode) abort: AbortSignal,
    pub(in crate::plugins::codemode) finished: std::sync::atomic::AtomicBool,
    /// The JS side stopped answering (its promise chain died): further calls
    /// fail instead of hanging.
    pub(in crate::plugins::codemode) detached: std::sync::atomic::AtomicBool,
    /// L18: set while one `next_extension_event` call is parked on `notify`.
    /// `Notify::notify_one` wakes exactly one waiter, so a second concurrent
    /// poll could never be woken by events meant for the first: refuse it
    /// loudly instead of parking it forever.
    pub(in crate::plugins::codemode) poll_active: std::sync::atomic::AtomicBool,
}

impl SandboxSession {
    pub(in crate::plugins::codemode) fn lock_events(
        &self,
    ) -> std::sync::MutexGuard<'_, EventQueue> {
        self.events
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    pub(in crate::plugins::codemode) fn push_event(&self, event: JsonValue) {
        let line = event.to_string();
        // Lifecycle events (`started` / `done`) bypass the bound: at most one
        // of each exists, and the JS loop cannot settle without `done`.
        if is_lifecycle_event(&line) {
            self.lock_events().push(line);
            // `notify_one` (not `notify_waiters`): a permit is stored when the
            // single consumer is not parked yet, so a poll that starts after
            // the push drains immediately instead of waiting for the next
            // event (the consumer is the one JS `codemodePoll` loop).
            self.notify.notify_one();
            return;
        }
        // M29: a `call`/`session` request is not a notification — the JS
        // side is awaiting its answer. There is at most one per outstanding
        // host call, so admitting it cannot grow the queue without bound the
        // way an unbounded notification stream could, and dropping it would
        // hang the script forever. The alternative (refusing the call and
        // settling the host side with an error) is what an UNRESPONSIVE
        // consumer needs, but that consumer is the same thread that would
        // have to deliver the refusal; admitting the request is the only
        // route that can actually settle.
        if is_awaited_request(&line) {
            self.lock_events().push(line);
            self.notify.notify_one();
            return;
        }
        let mut queue = self.lock_events();
        let deadline = std::time::Instant::now() + EVENT_ROOM_TIMEOUT;
        loop {
            if queue.queue.len() < MAX_SANDBOX_EVENTS || queue.coalesce_idle() {
                queue.push(line);
                drop(queue);
                self.notify.notify_one();
                return;
            }
            let now = std::time::Instant::now();
            if now >= deadline {
                let dropped = {
                    queue.dropped = queue.dropped.saturating_add(1);
                    queue.dropped
                };
                drop(queue);
                crate::ext_diag!(
                    "[ext] codemode run event queue full ({} events) and not drained for {:?}: dropping the event ({} dropped so far)",
                    MAX_SANDBOX_EVENTS,
                    EVENT_ROOM_TIMEOUT,
                    dropped
                );
                return;
            }
            let (next, _) = self
                .events_space
                .wait_timeout(queue, deadline - now)
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            queue = next;
        }
    }

    /// Pop the next event, awaiting one that has not arrived yet. A pop
    /// releases queue space, waking a parked producer.
    pub(in crate::plugins::codemode) async fn next_event(&self) -> String {
        loop {
            // Register the waiter BEFORE the queue check so a push between
            // the check and the await cannot be lost.
            let notified = self.notify.notified();
            if let Some(line) = self.lock_events().queue.pop_front() {
                // Release a producer parked on the full queue.
                self.events_space.notify_all();
                return line;
            }
            notified.await;
        }
    }

    /// Answer one pending call (`deliver`). `Ok` when the call was waiting.
    pub(in crate::plugins::codemode) fn deliver(
        &self,
        call_id: u64,
        reply: ToolCallReply,
    ) -> Result<(), String> {
        if self.finished.load(std::sync::atomic::Ordering::SeqCst) {
            return Err("the run has already finished".to_owned());
        }
        let pending = self
            .pending
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .remove(&call_id);
        let Some(pending) = pending else {
            return Err(format!("Call {call_id} is not waiting for a result"));
        };
        if let Some(index) = pending.record {
            let mut records = self
                .calls
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if let Some(record) = records.get_mut(index) {
                record.status = if reply.ok { "ok" } else { "error" }.to_owned();
                record.duration_ms = reply.duration_ms;
            }
        }
        let ordinal = self.progress.mark_delivered();
        let _ = ordinal;
        let _ = pending.reply.send(reply);
        Ok(())
    }

    /// The run reached its outcome: mark it finished and fail every call that
    /// is still waiting (upstream `finish()` aborts pending calls).
    pub(in crate::plugins::codemode) fn finish(&self) {
        if self
            .finished
            .swap(true, std::sync::atomic::Ordering::SeqCst)
        {
            return;
        }
        let drained: Vec<PendingCall> = {
            let mut pending = self
                .pending
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            pending.drain().map(|(_, call)| call).collect()
        };
        for call in drained {
            let _ = call.reply.send(ToolCallReply::failed("aborted".to_owned()));
        }
    }

    /// The VM consumed a delivered result (`__pir_ack`).
    pub(in crate::plugins::codemode) fn acknowledge(&self) {
        self.progress.mark_consumed();
        if self.mode == SandboxRunMode::Deterministic {
            self.push_event(serde_json::json!({
                "type": "idle",
                "seq": self.progress.consumed(),
                "issued": self.progress.issued(),
            }));
        }
    }
}

/// The responder of one extension sandbox run: every call goes to the JS
/// side — declared tools/globals through the sandbox's own table, everything
/// else flagged as a session call, which the JS side answers by running the
/// host session's in-flight tool set through `__pir_host.codemodeSessionCall`
/// (the builtin codemode tool's model, reachable from an extension). The
/// session hop deliberately goes through the JS side: the nested-call
/// pipeline must run in the extension runtime's own task context (the
/// `ctx.executeTool` path), not on the sandbox thread, or its `tool_call`
/// event dispatch starves.
pub(in crate::plugins::codemode) struct ExtensionResponder {
    pub(in crate::plugins::codemode) session: Arc<SandboxSession>,
    pub(in crate::plugins::codemode) declared_tools: Arc<std::collections::HashSet<String>>,
    pub(in crate::plugins::codemode) declared_globals: Arc<std::collections::HashSet<String>>,
    /// Whether the host session's tool set was available when the run
    /// started: undeclared names then go to the JS side (which runs them
    /// through `__pir_host.codemodeSessionCall`, re-resolving the executor at
    /// call time) instead of failing with upstream's `Unknown tool`.
    pub(in crate::plugins::codemode) session_tools: bool,
    pub(in crate::plugins::codemode) deterministic: bool,
}

impl ScriptToolResponder for ExtensionResponder {
    fn call(
        &self,
        target: ScriptTarget,
        name: String,
        args_json: String,
    ) -> BoxFuture<'static, ToolCallReply> {
        let session = Arc::clone(&self.session);
        let declared = match target {
            ScriptTarget::Tool => Arc::clone(&self.declared_tools),
            ScriptTarget::Global => Arc::clone(&self.declared_globals),
        };
        let has_session_tools = self.session_tools;
        let deterministic = self.deterministic;
        Box::pin(async move {
            // A deterministic run has no executors at all: every call goes to
            // the caller (upstream `start()`), declared or not.
            if deterministic || declared.contains(&name) {
                return session.dispatch_call(target, name, args_json, false).await;
            }
            if !has_session_tools {
                // Upstream's rejection for a name the sandbox does not know.
                return ToolCallReply::failed(format!(
                    "Unknown {} \"{name}\"",
                    if target == ScriptTarget::Tool {
                        "tool"
                    } else {
                        "global"
                    }
                ));
            }
            session.dispatch_call(target, name, args_json, true).await
        })
    }
}

impl SandboxSession {
    /// Hand one call to the JS side and await its answer. `session` marks a
    /// call the sandbox did not declare: the JS side answers it by running the
    /// host session's tool set (`__pir_host.codemodeSessionCall`).
    pub(in crate::plugins::codemode) async fn dispatch_call(
        &self,
        target: ScriptTarget,
        name: String,
        args_json: String,
        session: bool,
    ) -> ToolCallReply {
        if self.detached.load(std::sync::atomic::Ordering::SeqCst) {
            return ToolCallReply::failed("aborted".to_owned());
        }
        let id = self
            .next_call_id
            .fetch_add(1, std::sync::atomic::Ordering::SeqCst)
            + 1;
        let record = if target == ScriptTarget::Tool {
            let mut records = self
                .calls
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
        let (tx, rx) = tokio::sync::oneshot::channel::<ToolCallReply>();
        self.pending
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .insert(id, PendingCall { reply: tx, record });
        let args: JsonValue = serde_json::from_str(&args_json).unwrap_or(JsonValue::Null);
        self.push_event(serde_json::json!({
            "type": "call",
            "id": id,
            "target": target.as_str(),
            "name": name,
            "args": args,
            "session": session,
        }));
        // A dropped sender means the run finished (or was aborted) between
        // the call and its answer; the caller gets the standard failure.
        rx.await
            .unwrap_or_else(|_| ToolCallReply::failed("aborted".to_owned()))
    }
}
