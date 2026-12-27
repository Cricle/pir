use super::*;

// ─── The scheduler handle ───────────────────────────────────────────────────

/// Durable task scheduler of one storage.
///
/// Cheap to clone (one `Arc`). The host opens it, drives it with
/// [`resume`](TaskScheduler::resume), [`abort`](TaskScheduler::abort) and
/// [`join`](TaskScheduler::join).
#[derive(Clone)]
pub struct TaskScheduler {
    pub(crate) inner: Arc<SchedulerInner>,
}

impl std::fmt::Debug for TaskScheduler {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("TaskScheduler")
            .field("scheduling", &self.scheduling_state())
            .finish_non_exhaustive()
    }
}

impl TaskScheduler {
    /// Open a scheduler over `storage`, registering `tasks`.
    ///
    /// Loads every live task, changes surviving `running` tasks back to
    /// `pending` counting the restart, and arms recovery: a reconcile pass
    /// derives marks a crash left unapplied and finalizes held outcomes.
    /// Nothing is dispatched until [`TaskScheduler::resume`].
    pub async fn open(storage: Arc<dyn Storage>, tasks: Vec<Task>) -> Result<Self, StorageError> {
        Self::open_with(TaskSchedulerOptions::default(), storage, tasks).await
    }

    /// [`TaskScheduler::open`] with explicit options.
    pub async fn open_with(
        options: TaskSchedulerOptions,
        storage: Arc<dyn Storage>,
        tasks: Vec<Task>,
    ) -> Result<Self, StorageError> {
        let now: Arc<dyn Fn() -> i64 + Send + Sync> =
            options.now.clone().unwrap_or_else(|| Arc::new(system_now));
        let mut session_options = options.session.clone().unwrap_or(SessionOptions {
            now: Some(now.clone()),
            document_retention_ms: None,
            persist_within_ms: None,
            read_only: false,
            behaviours: None,
            telemetry: None,
            conversation_created: None,
        });
        // The scheduler option and the session option are two spellings of the
        // same viewer mode; either enables both.
        let read_only = options.read_only || session_options.read_only;
        session_options.read_only = read_only;
        // The scheduler shares the session's handle: `Harness` puts its
        // `HarnessOptions.telemetry` into `SessionOptions`, so phase spans,
        // counters and report events land in the same host sink as the
        // session's entry/submission events. Standalone schedulers can install
        // one through `TaskSchedulerOptions::session`.
        let telemetry = session_options
            .telemetry
            .clone()
            .unwrap_or_else(HarnessTelemetry::none);
        let catalogue = CatalogueHandle::new(tasks);
        let report = options
            .report
            .clone()
            .unwrap_or_else(|| Arc::new(|_, _| {}));
        let report_for_timers: Arc<dyn Fn(String) + Send + Sync> = {
            let report = report.clone();
            let telemetry = telemetry.clone();
            Arc::new(move |message: String| {
                // A native-timer callback that throws is a scheduler report
                // that never passes through `SchedulerInner::report`, so it
                // records its own telemetry shape (a task-less host error).
                if telemetry.enabled() {
                    telemetry.record_report(None, "host_error", None, None, None);
                }
                report(
                    &message,
                    ReportInfo::HostError {
                        callback: crate::errors::HostCallback::SetTimer,
                        task: None,
                    },
                );
            })
        };
        let timers = options
            .timers
            .clone()
            .unwrap_or_else(|| Timers::native(report_for_timers));
        // The scheduler owns the session, so its own report sink and timer set
        // are installed here: document eviction and failure reports otherwise
        // bypass the host (upstream `createSession({setTimer, onReport})`).
        let session = Session::open_with_report_and_timers(
            storage,
            session_options,
            Some(report.clone()),
            Some(timers.clone()),
        );
        let inner = Arc::new(SchedulerInner {
            session,
            catalogue: catalogue.clone(),
            now,
            settings: options
                .settings
                .clone()
                .unwrap_or_else(|| Arc::new(Settings::default)),
            timers,
            on_wake: options.on_wake.clone(),
            report,
            settle_outcome: options.settle_outcome.clone(),
            read_only,
            telemetry,
            state: Mutex::new(Indexes::default()),
            task_waiters: Mutex::new(HashMap::new()),
            idle_waiters: Mutex::new(Vec::new()),
            waiter_tokens: AtomicU64::new(1),
            wake_scheduled: AtomicBool::new(false),
            last_wake: Mutex::new(None),
            timer: Mutex::new(None),
            failed: AtomicBool::new(false),
        });

        // The internal commit listener must not panic: a panic would fail the
        // Session. Everything it does is lock-and-copy.
        let observer_listener: CommitListener = {
            let weak = Arc::downgrade(&inner);
            Arc::new(move |publication, _context| {
                if let Some(inner) = weak.upgrade() {
                    inner.observe(publication);
                }
            })
        };
        inner
            .session
            .handle()
            .maintain(move |line| {
                line.internal_listeners.add(observer_listener);
            })
            .await?;

        let scheduler = Self { inner };
        let closer_inner = scheduler.inner.clone();
        let closer: Arc<dyn Fn() + Send + Sync> = Arc::new(move || closer_inner.seal());
        scheduler
            .inner
            .session
            .handle()
            .maintain(move |line| line.close_listeners.push(closer.clone()))
            .await?;

        // Upstream's `Harness.beforeClose` runs `scheduler.join()`: signal
        // every invocation, wait for them, then write the tasks they ran back
        // as `pending` through `writeAtClose` — all after close sealed
        // admission and before the line closes storage. The hook holds the
        // scheduler weakly, so it never keeps the session alive past its owner.
        let joiner = Arc::downgrade(&scheduler.inner);
        let before_close: crate::session::line::BeforeCloseHook = Box::new(move || {
            Box::pin(async move {
                if let Some(inner) = joiner.upgrade() {
                    TaskScheduler { inner }.join().await;
                }
            })
        });
        scheduler
            .inner
            .session
            .handle()
            .register_before_close(before_close)?;

        let catalogue_inner = Arc::downgrade(&scheduler.inner);
        scheduler.inner.catalogue.subscribe(Arc::new(move || {
            if let Some(inner) = catalogue_inner.upgrade() {
                inner.kick();
            }
        }));

        scheduler.inner.open_commit().await?;
        // A viewer reconciles nothing: its own commits would be refused, and
        // the process that drives the session owns recovery (upstream returns
        // before the cascade and both schedules).
        if !scheduler.inner.read_only {
            scheduler
                .inner
                .with_state(|state| state.cascade_pending = true);
            scheduler.inner.schedule_reconcile();
            scheduler.inner.schedule_wake();
        }
        Ok(scheduler)
    }

    /// The session the scheduler owns.
    #[must_use]
    pub fn session(&self) -> &Session {
        &self.inner.session
    }

    /// The live task catalogue.
    #[must_use]
    pub fn catalogue(&self) -> CatalogueHandle {
        self.inner.catalogue.clone()
    }

    /// Run one reservation pass now (upstream `kick` + `drain`).
    ///
    /// Sets the dirty flag and drains when scheduling is enabled; the drain
    /// runs on a background task, exactly as a commit listener kicks it.
    pub fn kick(&self) {
        self.inner.kick();
    }

    /// Reserve and start eligible tasks until nothing is dirty.
    ///
    /// Normally the scheduler runs this itself after every change; calling it
    /// directly is useful for a host that wants a deterministic pass, such as a
    /// test.
    pub async fn drain(&self) {
        self.inner.clone().drain().await;
    }

    /// Enable scheduling and make due sleeps runnable (spec §5.6).
    ///
    /// Idempotent. A host wakeup, such as an alarm, calls this. A read-only
    /// scheduler runs nothing; [`Self::try_resume`] reports that refusal. This
    /// infallible form is the internal/test convenience (the Harness uses
    /// [`Self::try_resume`] so the upstream `ReadOnlySession` reaches callers).
    pub fn resume(&self) {
        let _ = self.try_resume();
    }

    /// [`Self::resume`] with the read-only refusal visible. Rejects with
    /// [`ReadOnlySession`](crate::errors::ReadOnlySession) before any
    /// state changes (upstream `resume()`).
    pub fn try_resume(&self) -> Result<(), StorageError> {
        if self.inner.read_only {
            return Err(StorageError::ReadOnly(ReadOnlySession::new(
                "running tasks",
            )));
        }
        self.inner.with_state(|state| {
            if !state.closing {
                state.enabled = true;
            }
        });
        self.inner.wake_due();
        self.inner.kick();
        Ok(())
    }

    /// Pause scheduling without closing. Dispatch already started finishes; no
    /// new reservation runs.
    pub fn pause(&self) {
        self.inner.with_state(|state| state.enabled = false);
    }

    /// Test seam: arm the foreground sleep timer exactly as a wake snapshot
    /// would, with `at` on the harness clock. A host fake `SetTimer` observes
    /// the armed delay, so the earliest-deadline rules can be asserted without
    /// waiting for real time.
    #[doc(hidden)]
    pub fn arm_timer_for_tests(&self, at: Option<i64>) {
        self.inner.arm_timer(at);
    }

    /// Test probe: registered waiters as `(task, idle)` counts. A cancelled
    /// wait must leave neither behind.
    #[doc(hidden)]
    pub fn waiter_counts_for_tests(&self) -> (usize, usize) {
        let tasks = self
            .inner
            .task_waiters
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .values()
            .map(Vec::len)
            .sum();
        let idle = self
            .inner
            .idle_waiters
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .len();
        (tasks, idle)
    }

    /// Whether scheduling is running, paused or closing.
    #[must_use]
    pub fn scheduling_state(&self) -> SchedulingState {
        self.inner.with_state(|state| {
            if state.closing {
                SchedulingState::Closing
            } else if state.enabled {
                SchedulingState::Running
            } else {
                SchedulingState::Paused
            }
        })
    }

    /// Run a task parked by the restart limit again: clears its restart count
    /// and enables scheduling. Does nothing for a task that is not parked;
    /// rejects for an unknown one.
    pub async fn retry_task(&self, id: TaskId) -> Result<(), StorageError> {
        let inner = self.inner.clone();
        self.inner
            .commit(move |tx, state| {
                Box::pin(async move {
                    let Some(current) = reconcile::read_task_in(state, id).await? else {
                        return Err(StorageError::invalid(format!("Task {id} does not exist")));
                    };
                    if current.state.is_terminal()
                        || matches!(current.state, TaskState::Completing { .. })
                        || !inner.parked(&current)
                    {
                        return Ok(());
                    }
                    tx.stage_task(progressed(&current), false);
                    Ok(())
                })
            })
            .await?;
        self.try_resume()?;
        Ok(())
    }

    /// Ask why a live task cannot run here, if it cannot (spec §5.4).
    ///
    /// A running task, an abort-marked one, and one holding its outcome are
    /// never blocked.
    #[must_use]
    pub fn blocked_reason(&self, record: &TaskRecord) -> Option<BlockedReason> {
        if matches!(record.state, TaskState::Running { .. })
            || matches!(record.state, TaskState::Completing { .. })
            || record.state.is_terminal()
        {
            return None;
        }
        // An abort request runs its handler or orphans the task; a `restart`
        // mark waits for the definition, blocked.
        if record.abort_requested && record.abort_reason.is_none() {
            return None;
        }
        if self.inner.parked(record) {
            return Some(BlockedReason::RestartLimit);
        }
        match reconcile::fit(&self.inner, record, &self.inner.catalogue.snapshot()) {
            Err(reason) => Some(reason),
            Ok(fit) => {
                if fit.migrates {
                    let has_migration = self
                        .inner
                        .catalogue
                        .snapshot()
                        .task(&record.kind)
                        .is_some_and(|task| task.migration().is_some());
                    if !has_migration {
                        return Some(BlockedReason::MigrationFailed);
                    }
                }
                None
            }
        }
    }

    /// When the scheduler next needs a running process (spec §5.6).
    ///
    /// Synchronous, from memory.
    #[must_use]
    pub fn wake(&self) -> Wake {
        self.inner.wake()
    }

    /// Signal every invocation and wait for them, then write the tasks they ran
    /// back as `pending` through the session's close-time write path (upstream
    /// `scheduler.join()` → `writeAtClose`), **without** incrementing
    /// `restarts` (spec §5.4).
    ///
    /// `close` runs this as a before-close hook, so it also happens when a host
    /// closes the session directly. A host that calls it early gets the same
    /// effect: the stopped set is taken, so a later close writes nothing more.
    ///
    /// The write is a normal commit, and a host may call this before the
    /// facade's seal; after the seal (the hook path) it uses
    /// [`SessionHandle::write_at_close`](crate::session::line::SessionHandle::write_at_close)
    /// so the batch still reaches storage with nothing published.
    pub async fn join(&self) {
        // Seal first: an in-flight step then applies rule 2 and ends its
        // invocation, and no fresh phase or abort invocation starts. The
        // write-back below is deliberately not a scheduler commit: it runs
        // after the session sealed admission.
        self.inner.seal();
        // A reservation commit already admitted before the seal may still
        // create an invocation; repeat until the map stays empty.
        let mut stopped: Vec<Arc<Invocation>> = Vec::new();
        loop {
            let batch: Vec<Arc<Invocation>> = self
                .inner
                .with_state(|state| state.invocations.values().cloned().collect());
            let fresh: Vec<Arc<Invocation>> = batch
                .into_iter()
                .filter(|invocation| !stopped.iter().any(|seen| Arc::ptr_eq(seen, invocation)))
                .collect();
            if fresh.is_empty() {
                break;
            }
            for invocation in &fresh {
                invocation.signal.abort();
            }
            for invocation in &fresh {
                // An abort SIGNALS a handler; it cannot interrupt one that is
                // blocked outside the loop (a synchronous host callback, a
                // tool that never polls its cancel token). Waiting is the
                // specified behaviour — spec §5.4's write-at-close has to see
                // the settled state, and writing `pending` for a handler that
                // is still running would be a lie the next reopen acts on
                // (P3-6). So there is no timeout: what close owes the caller
                // is a truthful record, not a bounded wait. What it must not
                // be is SILENT while it waits, or a stuck handler looks like a
                // deadlock with no clue which one.
                self.inner.wait_done_reporting_stall(invocation).await;
            }
            stopped.extend(fresh);
        }
        if stopped.is_empty() {
            return;
        }
        let inner = self.inner.clone();
        let ids: Vec<TaskId> = stopped.iter().map(|invocation| invocation.id).collect();
        // The close-time batch is computed from the scheduler's live mirror at
        // write time (upstream passes a callback to `writeAtClose` for exactly
        // this reason), so a commit that settled between the wait and the
        // write is reflected.
        let write = self
            .inner
            .session
            .handle()
            .write_at_close(move |_state| {
                let mut pending = Vec::new();
                for id in &ids {
                    if let Some(record) = inner.live_record(*id) {
                        if matches!(record.state, TaskState::Running { .. }) {
                            pending.push(record);
                        }
                    }
                }
                pending
                    .into_iter()
                    .map(|record| {
                        let mut next = (*record).clone();
                        next.state = TaskState::Pending {
                            checkpoint: checkpoint_of(&record.state).clone(),
                        };
                        // No `restarts` increment: a close is not a crash.
                        StorageWrite::Task {
                            value: std::sync::Arc::new(next),
                        }
                    })
                    .collect()
            })
            .await;
        let _ = write;
    }

    /// Cancel every invocation, write the tasks they ran back as `pending`, and
    /// close the session the scheduler owns.
    ///
    /// The write-back runs as the session's before-close hook (upstream
    /// `Harness.beforeClose` → `scheduler.join()`), so an explicit
    /// `session.close()` on this scheduler's session gets it too. `join` here
    /// is idempotent: an invocation already stopped is not written twice.
    pub async fn close(&self) -> Result<(), StorageError> {
        self.join().await;
        self.inner.session.close().await
    }

    /// Mark a task for abort (spec §5.4).
    ///
    /// Commits the abort mark (or settles a task no definition can take as
    /// `orphaned` when nothing it owns is live), then joins the run invocation
    /// seen on the line. The abort invocation starts once the task's ordinary
    /// owned work is gone. A `completing` task is only marked.
    pub async fn abort(&self, id: TaskId) -> Result<AbortResult, StorageError> {
        self.inner.abort(id, false).await
    }

    /// [`TaskScheduler::abort`] keeping a `restart` mark (an owner's own
    /// cleanup).
    pub async fn abort_keep_restart(&self, id: TaskId) -> Result<AbortResult, StorageError> {
        self.inner.abort(id, true).await
    }

    /// `Conversation.abort()`: mark every live non-background task ordinary
    /// traversal from the conversation reaches, then wait until the scope is
    /// idle.
    ///
    /// With `background`, traversal crosses background boundaries and the wait
    /// covers every task it reached.
    pub async fn abort_conversation(
        &self,
        conversation: ConversationId,
        background: bool,
    ) -> Result<(), StorageError> {
        let reached = self
            .inner
            .mark_conversation(conversation, background)
            .await?;
        if background {
            // The commit's marks are the operation's admission boundary:
            // background work created afterwards is neither marked nor awaited.
            for id in reached {
                let _ = self.inner.wait_for_task(id).await;
            }
        }
        self.inner.wait_for_idle(Some(conversation)).await
    }

    /// Wait for a terminal receipt (spec §5.4).
    ///
    /// Checks and registers on the line so no terminal publication falls
    /// between them.
    pub async fn wait_for_task(&self, id: TaskId) -> Result<TaskRecord, StorageError> {
        self.inner
            .wait_for_task(id)
            .await
            .map(|record| (*record).clone())
    }

    /// Resolve when ordinary traversal from the conversation, or from every
    /// ownerless conversation, reaches no live non-background task.
    pub async fn wait_for_idle(
        &self,
        conversation: Option<ConversationId>,
    ) -> Result<(), StorageError> {
        self.inner.wait_for_idle(conversation).await
    }

    /// Scheduling state and every live task with its derived state.
    ///
    /// Runs no task code. A pending migration shows as `Ready` with
    /// `migrates`; only a migration the scheduler already tried shows as
    /// `Blocked`.
    pub async fn inspect(&self) -> Result<Inspection, StorageError> {
        self.inner.load_scopes().await?;
        let catalogue = self.inner.catalogue.snapshot();
        let (live, scheduling, reconciling) = self.inner.with_state(|state| {
            (
                state.live.values().cloned().collect::<Vec<_>>(),
                if state.closing {
                    SchedulingState::Closing
                } else if state.enabled {
                    SchedulingState::Running
                } else {
                    SchedulingState::Paused
                },
                state.cascade_pending
                    || !state.finalize_checks.is_empty()
                    || !state.fail_fast_checks.is_empty(),
            )
        });
        let tasks = live
            .iter()
            .map(|record| TaskInspection {
                record: (**record).clone(),
                state: reconcile::inspect_task(self.inner.as_ref(), record, &catalogue),
            })
            .collect();
        Ok(Inspection {
            scheduling,
            tasks,
            reconciling,
        })
    }

    /// Create a task of one of the scheduler's definitions.
    ///
    /// A convenience for hosts that hold executable definitions: the session's
    /// own `create_task` takes metadata (`TaskDefinitionLike`), while the
    /// scheduler's catalogue carries the `initial` function.
    pub async fn create_task(
        &self,
        definition: &Arc<dyn ErasedTask>,
        input: Value,
        options: crate::session::transaction::TaskOptions,
    ) -> Result<TaskId, StorageError> {
        let adapter = ErasedDefinitionLike {
            kind: definition.name().to_owned(),
            version: definition.version(),
            initial: definition.as_definition().initial,
        };
        self.inner
            .session
            .create_task(&adapter, input, options, Context::background())
            .await
    }

    /// A committed task record.
    pub async fn get_task(&self, id: TaskId) -> Result<Option<TaskRecord>, StorageError> {
        self.inner.read_task(id).await
    }

    /// A conversation handle bound to this scheduler.
    #[must_use]
    pub fn conversation(&self, id: ConversationId) -> ConversationHandle {
        ConversationHandle {
            inner: self.inner.clone(),
            id,
        }
    }
}

/// A conversation handle bound to a scheduler.
#[derive(Clone, Debug)]
pub struct ConversationHandle {
    pub(crate) inner: Arc<SchedulerInner>,
    pub(crate) id: ConversationId,
}

impl ConversationHandle {
    /// The conversation identifier.
    #[must_use]
    pub fn id(&self) -> ConversationId {
        self.id
    }

    /// `Conversation.abort()` (spec §5.4).
    pub async fn abort(&self, background: bool) -> Result<(), StorageError> {
        let reached = self.inner.mark_conversation(self.id, background).await?;
        if background {
            for id in reached {
                let _ = self.inner.wait_for_task(id).await;
            }
        }
        self.inner.wait_for_idle(Some(self.id)).await
    }

    /// Resolve when the conversation's ordinary scope is idle.
    pub async fn wait_for_idle(&self) -> Result<(), StorageError> {
        self.inner.wait_for_idle(Some(self.id)).await
    }
}

/// An adapter presenting an erased definition to `Session::create_task`.
pub(crate) struct ErasedDefinitionLike {
    pub(crate) kind: String,
    pub(crate) version: i64,
    pub(crate) initial: crate::harness::task::InitialFn,
}

impl crate::session::facade::TaskDefinitionLike for ErasedDefinitionLike {
    fn kind(&self) -> &str {
        &self.kind
    }

    fn version(&self) -> i64 {
        self.version
    }

    fn initial(&self, input: &Value) -> Value {
        (self.initial)(input)
    }
}
