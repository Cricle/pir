use super::*;

// ─── Ownership tree ─────────────────────────────────────────────────────────

/// A node of the ownership tree: a task, or a conversation (spec §5.5).
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Node {
    /// A task node.
    Task(TaskId),
    /// A conversation node.
    Conversation(ConversationId),
}

/// The immutable ownership fields of a task.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct TaskNode {
    /// Conversation that owns the task.
    pub conversation_id: ConversationId,
    /// Owning task; absent for a conversation-owned task.
    pub owner: Option<TaskId>,
    /// Whether the task is excluded from idle waits and cascades.
    pub background: bool,
}

/// Where a walk up the ownership tree continues.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Up {
    /// An owner task.
    Task(TaskId),
    /// A conversation.
    Conversation(ConversationId),
}

/// The node a task hangs from: its owner task, or its conversation.
#[must_use]
pub fn parent_node(node: TaskNode) -> Node {
    node.owner
        .map_or(Node::Conversation(node.conversation_id), Node::Task)
}

/// The ownership fields of a stored record.
#[must_use]
pub fn node_of(record: &TaskRecord) -> TaskNode {
    TaskNode {
        conversation_id: record.conversation_id,
        owner: record.owner,
        background: record.background,
    }
}

/// Where a walk up from `node` continues.
#[must_use]
pub fn parent_of(node: TaskNode) -> Up {
    match node.owner {
        Some(owner) => Up::Task(owner),
        None => Up::Conversation(node.conversation_id),
    }
}

// ─── Invocations ────────────────────────────────────────────────────────────

/// What an invocation runs (spec §5.4: volatile, derived from the durable mark).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum InvocationMode {
    /// Runs phases.
    Run,
    /// Runs the abort handler once.
    Abort,
}

impl InvocationMode {
    /// The upstream mode string.
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Run => "run",
            Self::Abort => "abort",
        }
    }
}

/// One in-memory execution of a task in run or abort mode.
pub struct Invocation {
    /// The task.
    pub id: TaskId,
    /// The task's registered name, as of its reservation.
    pub kind: String,
    /// The extension that installed the definition this invocation runs, as of
    /// its reservation (upstream `Invocation.extension`); `None` for a built-in
    /// task.
    pub extension: Option<String>,
    /// The conversation that owns the task.
    pub conversation_id: ConversationId,
    /// Run or abort.
    pub mode: InvocationMode,
    /// First phase of the first invocation of a task loaded by this process's
    /// open recovery. Consumed when that phase span starts so later phases in
    /// the same invocation are not reported as resumed (upstream phase spans
    /// carry `resumed` only for the recovered invocation's first phase).
    pub resumed: AtomicBool,
    /// Signalled when the invocation ends; handler contexts inherit it.
    pub signal: Arc<AbortSignal>,
    /// The task's stored trace carrier at reservation: its first submission's
    /// carrier, or the owner carrier inherited at dispatch. A child task
    /// created by this invocation carries it forward.
    pub(crate) trace: Option<TraceCarrier>,
    /// The task's creation-time link carriers, only while this is its first
    /// run (`started_at` is unset at reservation). Restarts do not repeat
    /// creation spans, matching upstream `Invocation.links`.
    pub(crate) links: Vec<TraceCarrier>,
    /// The active `pi.durable.phase` span handle, when telemetry is installed.
    pub(crate) phase_span: AtomicU64,
    /// The `tool.name` / `tool.call_id` end attributes of the active phase,
    /// published by the tool host at settlement and taken when the span ends.
    pub(crate) phase_tool: Mutex<Option<(String, String)>>,
    /// Watches acquired through the runtime; stopped at invocation end.
    pub(crate) watches: Mutex<Vec<DocumentWatch>>,
    /// Timers armed through the runtime; disarmed at invocation end.
    pub(crate) timers: Mutex<Vec<Arc<TimerHandle>>>,
    pub(crate) ended: AtomicBool,
    pub(crate) done: Arc<Notify>,
    /// The task running this invocation's loop, once started.
    pub(crate) join: Mutex<Option<tokio::task::JoinHandle<()>>>,
}

impl std::fmt::Debug for Invocation {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Invocation")
            .field("id", &self.id)
            .field("kind", &self.kind)
            .field("extension", &self.extension)
            .field("mode", &self.mode)
            .field("ended", &self.ended())
            .finish()
    }
}

/// How long close may wait on one invocation before it says so.
///
/// Not a deadline — close has none, by design (see [`TaskScheduler::join`]).
/// This is the point at which the wait stops being explainable as normal work
/// and becomes something a host should know about.
pub(crate) const CLOSE_STALL_WARN: std::time::Duration = std::time::Duration::from_secs(30);

impl SchedulerInner {
    /// Wait for `invocation` to end, reporting once if it takes too long.
    ///
    /// Close waits without a deadline because the write that follows must
    /// record what actually happened (spec §5.4). A handler blocked outside the
    /// loop therefore stalls close for as long as it stays blocked, and the only
    /// honest thing to add is visibility: which task, and how long, so a host
    /// debugging a hung shutdown does not have to guess. The report travels the
    /// scheduler's own channel (`ReportInfo::TaskError`) rather than a log
    /// macro, because this crate has no logger — the host owns reporting.
    pub(crate) async fn wait_done_reporting_stall(self: &Arc<Self>, invocation: &Arc<Invocation>) {
        let started = std::time::Instant::now();
        let wait = invocation.wait_done();
        tokio::pin!(wait);
        if tokio::time::timeout(CLOSE_STALL_WARN, wait).await.is_ok() {
            return;
        }
        let id = invocation.id;
        let kind = invocation.kind.clone();
        let conversation_id = invocation.conversation_id;
        let extension = invocation.extension.clone();
        self.report(
            format!(
                "close has waited {}s for task {id} to acknowledge its abort; the handler is \
                 blocked outside the run loop and close cannot force it to settle",
                started.elapsed().as_secs()
            ),
            ReportInfo::TaskError {
                task: ReportTask {
                    id,
                    kind,
                    conversation_id,
                },
                extension,
            },
        );
        // Keep waiting: see the caller's comment. This arm exists so the wait is
        // observable, not to bound it.
        invocation.wait_done().await;
    }
}

impl Invocation {
    pub(crate) fn new(
        record: &TaskRecord,
        mode: InvocationMode,
        extension: Option<String>,
        resumed: bool,
    ) -> Self {
        Self {
            id: record.id,
            kind: record.kind.clone(),
            extension,
            conversation_id: record.conversation_id,
            mode,
            resumed: AtomicBool::new(resumed),
            signal: Arc::new(AbortSignal::new()),
            trace: record.trace.clone(),
            links: if record.started_at.is_none() {
                record.links.clone()
            } else {
                Vec::new()
            },
            phase_span: AtomicU64::new(0),
            phase_tool: Mutex::new(None),
            watches: Mutex::new(Vec::new()),
            timers: Mutex::new(Vec::new()),
            ended: AtomicBool::new(false),
            done: Arc::new(Notify::new()),
            join: Mutex::new(None),
        }
    }

    /// Whether the invocation already ended.
    #[must_use]
    pub fn ended(&self) -> bool {
        self.ended.load(Ordering::Acquire)
    }

    /// The context handlers run with: the invocation signal, no caller
    /// cancellation, and the active phase span when one was started.
    #[must_use]
    pub fn handler_context(&self) -> Context {
        let context = Context::with_shared_signal(self.signal.clone());
        match self.phase_span() {
            Some(span) => context.with_span_handle(span),
            None => context,
        }
    }

    /// Record the active `pi.durable.phase` span for the running handler.
    pub(crate) fn set_phase_span(&self, span: Option<SpanHandle>) {
        self.phase_span
            .store(span.map_or(0, SpanHandle::id), Ordering::Release);
    }

    /// The active `pi.durable.phase` span, if a handler is running with one.
    #[must_use]
    pub(crate) fn phase_span(&self) -> Option<SpanHandle> {
        match self.phase_span.load(Ordering::Acquire) {
            0 => None,
            id => Some(SpanHandle::new(id)),
        }
    }

    /// The task's stored trace carrier, as of its reservation.
    #[must_use]
    pub(crate) fn trace_carrier(&self) -> Option<&TraceCarrier> {
        self.trace.as_ref()
    }

    /// Creation-time link carriers for this invocation (empty after the first
    /// run of a task).
    #[must_use]
    pub(crate) fn links(&self) -> &[TraceCarrier] {
        &self.links
    }

    /// Record the tool identity of the active phase for its end attributes.
    ///
    /// Called by the tool host when a `pi.tool` phase settles; the pair is
    /// consumed by `SchedulerInner::finish_phase` when the span ends. Each
    /// phase has at most one tool identity, so a later value replaces an
    /// earlier one.
    pub(crate) fn set_phase_tool(&self, tool_name: &str, call_id: &str) {
        let mut slot = self
            .phase_tool
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        *slot = Some((tool_name.to_owned(), call_id.to_owned()));
    }

    /// Take the pending tool identity of the active phase, clearing the slot.
    pub(crate) fn take_phase_tool(&self) -> Option<(String, String)> {
        self.phase_tool
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .take()
    }

    pub(crate) fn add_watch(&self, watch: DocumentWatch) {
        let mut watches = self
            .watches
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if self.ended() {
            drop(watches);
            watch.stop();
            return;
        }
        watches.push(watch);
    }

    pub(crate) fn set_join(&self, handle: tokio::task::JoinHandle<()>) {
        *self
            .join
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(handle);
    }

    pub(crate) fn add_timer(&self, timer: Arc<TimerHandle>) {
        {
            let mut timers = self
                .timers
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            // `finish` swaps `ended` before draining the timer list. Checking
            // it under the same lock closes the add-after-finish race: either
            // this push is seen by `finish`'s drain, or the timer is cancelled
            // below and can never fire after the invocation ended.
            if !self.ended() {
                timers.push(timer);
                return;
            }
        }
        timer.cancel();
    }

    /// Resolve once the invocation ended. Safe to call before or after the end.
    pub async fn wait_done(&self) {
        // `Notify::notified` registers the waiter when it is first polled or
        // explicitly enabled, and the waiter list is checked before the future
        // suspends. Arming with `enable` *before* the flag check closes the
        // window in which an end between the two would strand this caller.
        loop {
            let notified = self.done.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();
            if self.ended() {
                return;
            }
            notified.await;
        }
    }

    /// End the invocation: its runtime operations reject from now on, its
    /// signal aborts, its watches stop, its timers are disarmed.
    pub(crate) fn finish(&self) {
        if self.ended.swap(true, Ordering::AcqRel) {
            return;
        }
        for watch in self
            .watches
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .drain(..)
        {
            watch.stop();
        }
        for timer in self
            .timers
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .drain(..)
        {
            timer.cancel();
        }
        self.signal.abort();
        self.done.notify_waiters();
    }
}
