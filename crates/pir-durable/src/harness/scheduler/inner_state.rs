use super::*;

impl SchedulerInner {
    /// Run `f` with the indexes locked. Never `await` inside `f`.
    pub(crate) fn with_state<T>(&self, f: impl FnOnce(&mut Indexes) -> T) -> T {
        let mut state = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        f(&mut state)
    }

    /// A shared snapshot of one live task record.
    pub(crate) fn live_record(&self, id: TaskId) -> Option<Arc<TaskRecord>> {
        self.with_state(|state| state.live.get(&id).cloned())
    }

    /// The current harness clock.
    ///
    /// A host clock that panics is reported as a `host_error` for `now` and
    /// read as `0`, so one bad reading does not unwind into the scheduler.
    pub(crate) fn now(&self) -> i64 {
        match std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| (self.now)())) {
            Ok(now) => now,
            Err(payload) => {
                self.report(
                    panic_message(payload),
                    ReportInfo::HostError {
                        callback: HostCallback::Now,
                        task: None,
                    },
                );
                0
            }
        }
    }

    /// Whether close began.
    pub(crate) fn is_closing(&self) -> bool {
        self.with_state(|state| state.closing)
    }

    /// The effective restart limit; `None` never parks.
    ///
    /// Host settings that panic are reported as a `host_error` for `settings`
    /// and read as the default limit, as upstream `#restartLimit` does.
    pub(crate) fn restart_limit(&self) -> Option<u32> {
        match std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| (self.settings)())) {
            Ok(settings) => match settings.restart_limit {
                RestartLimit::Infinite => None,
                RestartLimit::Limit(limit) => Some(limit),
            },
            Err(payload) => {
                self.report(
                    panic_message(payload),
                    ReportInfo::HostError {
                        callback: HostCallback::Settings,
                        task: None,
                    },
                );
                Some(DEFAULT_RESTART_LIMIT)
            }
        }
    }

    /// Whether `record` is parked at the restart limit.
    pub(crate) fn parked(&self, record: &TaskRecord) -> bool {
        parked_at_limit(record, self.restart_limit())
    }

    /// Whether an abort invocation of a task cut off at the restart limit must
    /// be settled `faulted` instead of run again (spec §5.4).
    pub(crate) fn abort_cut_off(&self, record: &TaskRecord) -> bool {
        self.restart_limit()
            .is_some_and(|limit| record.restarts.unwrap_or(0) >= i64::from(limit))
    }

    /// Report a failure to the host.
    ///
    /// The report is also recorded through
    /// [`HarnessTelemetry::record_report`] — the `pi.durable.report` event and
    /// the `pi.durable.reports` counter — as upstream's `safeReport` does.
    /// The sink's own panic is dropped, never fatal (upstream `contained`).
    pub(crate) fn report(&self, message: impl Into<String>, info: ReportInfo) {
        self.report_with_span(None, message, info);
    }

    /// [`SchedulerInner::report`] attached to `span`, when one is active.
    pub(crate) fn report_with_span(
        &self,
        span: Option<SpanHandle>,
        message: impl Into<String>,
        info: ReportInfo,
    ) {
        let message = message.into();
        if self.telemetry.enabled() {
            let (report_type, reason, extension, task_id) = report_telemetry(&info);
            self.telemetry
                .record_report(span, report_type, reason, extension, task_id);
        }
        let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            (self.report)(&message, info);
        }));
    }

    /// The extension that installed the definition of `kind`, when known.
    pub(crate) fn installer(&self, kind: &str) -> Option<String> {
        self.catalogue.snapshot().installer(kind).map(str::to_owned)
    }

    /// The report payload for a task.
    pub(crate) fn about_task(&self, record: &TaskRecord) -> ReportTask {
        ReportTask {
            id: record.id,
            kind: record.kind.clone(),
            conversation_id: record.conversation_id,
        }
    }

    // ─── Line helpers ───────────────────────────────────────────────────────

    /// Run one scheduler commit on the session line.
    ///
    /// The callback may `await` inside the commit (a chain load read), and its
    /// value is boxed for the line's reply channel here, so call sites return
    /// ordinary `Result<T, StorageError>`.
    pub(crate) async fn commit<T, F>(&self, run: F) -> Result<T, StorageError>
    where
        T: Send + 'static,
        F: for<'a> FnOnce(&'a mut Transaction, &'a SessionState<'_>) -> SchedulerFuture<'a, T>
            + Send
            + 'static,
    {
        self.session
            .commit_scoped(
                TransactionScope::default(),
                Context::background(),
                move |tx, state| {
                    Box::pin(async move {
                        let value = run(tx, state).await?;
                        Ok(Box::new(value) as crate::session::line::JobValue)
                    })
                },
            )
            .await
    }

    /// Run one read job on the line.
    pub(crate) async fn read_on_line<T, F>(&self, run: F) -> Result<T, StorageError>
    where
        T: Send + 'static,
        F: for<'a> FnOnce(&'a SessionState<'_>) -> SchedulerFuture<'a, T> + Send + 'static,
    {
        self.session
            .handle()
            .read_on_line(move |state| {
                Box::pin(async move {
                    let value = run(state).await?;
                    Ok(Box::new(value) as crate::session::line::JobValue)
                })
            })
            .await
    }

    /// Read one committed task.
    pub(crate) async fn read_task(&self, id: TaskId) -> Result<Option<TaskRecord>, StorageError> {
        self.session.task(id, &Context::background()).await
    }

    /// Read one committed conversation.
    pub(crate) async fn read_conversation(
        &self,
        id: ConversationId,
    ) -> Result<Option<ConversationRecord>, StorageError> {
        self.session.conversation(id, &Context::background()).await
    }

    /// Stage one task record, stamping lifecycle times the way the Session's
    /// `set_task` does (spec §5.3).
    ///
    /// The record is a replacement of one the scheduler read from the
    /// committed table, so `created` is false. `started_at` is stamped at the
    /// first change to `running` and `ended_at` at the change to `terminal`;
    /// once set, each carries over from the replaced (candidate or committed)
    /// record, so `started_at` survives waits, a hold and reopen.
    pub(crate) fn stage(&self, tx: &mut Transaction, mut record: TaskRecord) {
        let now = self.now();
        // Only the two lifecycle stamps carry over; cloning the whole record
        // (input and checkpoint payloads included) on every commit is not
        // needed.
        let (previous_started, previous_ended) = match tx.staged_task(record.id) {
            Some(previous) => (previous.started_at, previous.ended_at),
            None => self.with_state(|state| {
                state.live.get(&record.id).map_or((None, None), |previous| {
                    (previous.started_at, previous.ended_at)
                })
            }),
        };
        let running = matches!(record.state, TaskState::Running { .. });
        let terminal = record.state.is_terminal();
        record.started_at = previous_started
            .or(record.started_at)
            .or_else(|| running.then_some(now));
        record.ended_at = previous_ended
            .or(record.ended_at)
            .or_else(|| terminal.then_some(now));
        tx.stage_task(record, false);
    }

    // ─── Tracking ───────────────────────────────────────────────────────────

    /// Bring the indexes in line with one committed record (upstream `#track`).
    pub(crate) fn track(
        &self,
        state: &mut Indexes,
        previous: Option<&PriorRecord>,
        record: Arc<TaskRecord>,
    ) {
        let id = record.id;
        if let Some(previous) = previous {
            for member in &previous.waiting_on {
                remove_from(&mut state.waiters, *member, id);
            }
        }
        if record.state.is_terminal() {
            if !state.closing && previous.is_some_and(|previous| !previous.terminal) {
                self.telemetry.tasks_active(&record.kind, -1);
            }
            let node = node_of(&record);
            state.live.remove(&id);
            state.sleeping.remove(&id);
            state.intent.remove(&id);
            state.runnable.remove(&id);
            state.finalize_checks.remove(&id);
            state.parked.remove(&id);
            state.unloaded.remove(&id);
            state.settled.insert(id, node);
            release(state, node);
            if let Some(waiters) = state.waiters.get(&id).cloned() {
                for waiter in waiters {
                    state.runnable.insert(waiter);
                }
            }
            relist(state, Node::Task(id));
            return;
        }
        state.live.insert(id, Arc::clone(&record));
        if previous.is_none() {
            if !state.closing {
                self.telemetry.tasks_active(&record.kind, 1);
            }
            if !known(state, parent_node(node_of(&record))) {
                state.unloaded.insert(id);
            }
            relist(state, Node::Task(id));
        }
        if cancellation_intent(&record) {
            state.intent.insert(id);
        } else {
            state.intent.remove(&id);
        }
        if matches!(record.state, TaskState::Completing { .. }) {
            state.runnable.remove(&id);
            state.finalize_checks.insert(id);
        } else {
            state.runnable.insert(id);
        }
        if let TaskState::Waiting { on, .. } = &record.state {
            for member in on {
                add_to(&mut state.waiters, *member, id);
            }
        }
        if matches!(record.state, TaskState::Sleeping { .. }) {
            state.sleeping.insert(id);
        } else {
            state.sleeping.remove(&id);
        }
    }
}
