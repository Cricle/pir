use super::*;

impl SchedulerInner {
    /// Apply a publication synchronously on the line (upstream `#observe`).
    pub(crate) fn observe(self: &Arc<Self>, publication: &CommitPublication) {
        use crate::session::publication::{CommitChange, TableCommitChange};
        // Edges first, so tasks created in a new conversation hang from it.
        for change in &publication.changes {
            if let CommitChange::Table(TableCommitChange::Conversation(record)) = change {
                let mut state = self
                    .state
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                if let std::collections::hash_map::Entry::Vacant(slot) =
                    state.edges.entry(record.id)
                {
                    let owner = record.owner.as_ref().map(|owner| owner.task_id);
                    slot.insert(owner);
                    relist(&mut state, Node::Conversation(record.id));
                }
            }
        }
        let mut failed: Vec<TaskId> = Vec::new();
        let mut changed = false;
        let mut reconcile = false;
        let mut signal: Vec<TaskId> = Vec::new();
        let mut updated: Vec<Arc<TaskRecord>> = Vec::new();
        {
            let mut state = self
                .state
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            for change in &publication.changes {
                let CommitChange::Table(TableCommitChange::Task(record)) = change else {
                    continue;
                };
                changed = true;
                // The publication already owns the record behind an `Arc`
                // (`CommitPublication::build`); the live map, waiters and the
                // new-record scan share that one copy instead of cloning the
                // input/checkpoint payloads again here.
                let record = Arc::clone(record);
                // Derive every decision from a small snapshot: the previous
                // record is gone from `live` after the insert and cloning it
                // would copy its payloads on every commit.
                let previous = state.live.get(&record.id).map(|r| PriorRecord::of(r));
                if failed_outcome(&record) && previous.as_ref().is_none_or(|prev| !prev.failed) {
                    failed.push(record.id);
                }
                self.track(&mut state, previous.as_ref(), Arc::clone(&record));
                if record.state.is_terminal() {
                    state.failed_migrations.remove(&record.id);
                    state.fail_fast_checks.remove(&record.id);
                    drop(state);
                    self.resolve_task_waiters(record.id, Ok(record));
                    state = self
                        .state
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner);
                    reconcile = true;
                    continue;
                }
                if record.abort_requested
                    && previous.as_ref().is_none_or(|prev| !prev.abort_requested)
                {
                    state.cascade_pending = true;
                    signal.push(record.id);
                }
                if previous.as_ref().is_some_and(|prev| prev.abort_reason)
                    && record.abort_reason.is_none()
                {
                    state.cascade_pending = true;
                }
                if matches!(record.state, TaskState::Completing { .. })
                    && previous.as_ref().is_none_or(|prev| !prev.completing)
                {
                    if cancellation_intent(&record) {
                        state.cascade_pending = true;
                    }
                    reconcile = true;
                }
                if let TaskState::Waiting {
                    policy: JoinPolicy::FailFast,
                    ..
                } = record.state
                {
                    if previous.as_ref().is_none_or(|prev| !prev.waiting) {
                        state.fail_fast_checks.insert(record.id);
                        reconcile = true;
                    }
                }
                if previous.is_none() {
                    updated.push(Arc::clone(&record));
                }
            }
            for id in &failed {
                for waiter in state.waiters.get(id).cloned().unwrap_or_default() {
                    if state.live.get(&waiter).is_some_and(|record| {
                        matches!(
                            record.state,
                            TaskState::Waiting {
                                policy: JoinPolicy::FailFast,
                                ..
                            }
                        )
                    }) {
                        state.fail_fast_checks.insert(waiter);
                        reconcile = true;
                    }
                }
            }
        }
        for id in signal {
            let marked = self.with_state(|state| {
                state
                    .live
                    .get(&id)
                    .is_some_and(|record| record.abort_requested)
            });
            if !marked {
                continue;
            }
            if let Some(invocation) = self.with_state(|state| state.invocations.get(&id).cloned()) {
                if invocation.mode == InvocationMode::Run {
                    invocation.signal.abort();
                }
            }
        }
        for record in &updated {
            let needs = self.with_state(|state| {
                if state.unloaded.contains(&record.id) {
                    true
                } else {
                    !record.background
                        && !record.abort_requested
                        && below_cancelled(state, parent_of(node_of(record)))
                }
            });
            if needs {
                reconcile = true;
            }
        }
        if self.with_state(|state| state.cascade_pending) {
            reconcile = true;
        }
        if reconcile {
            self.schedule_reconcile();
        }
        self.settle_idle();
        if changed {
            self.kick();
        }
    }

    /// Close listener: seal the scheduler (spec §5.4 `close()`).
    pub(crate) fn seal(&self) {
        let was_open = self.with_state(|state| {
            let was_open = !state.closing;
            state.closing = true;
            state.enabled = false;
            was_open
        });
        // Live tasks were counted by `track`; close is the settlement that
        // releases every one still live. Only the first seal decrements, and
        // the list is built only with a sink installed.
        if was_open && self.telemetry.enabled() {
            let tasks: Vec<String> = self.with_state(|state| {
                state
                    .live
                    .values()
                    .map(|record| record.kind.clone())
                    .collect()
            });
            for task in tasks {
                self.telemetry.tasks_active(&task, -1);
            }
        }
        if let Some(armed) = self
            .timer
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .take()
        {
            armed.handle.cancel();
        }
        let error = StorageError::closed("Session");
        let waiters = std::mem::take(
            &mut *self
                .task_waiters
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner),
        );
        for (_, senders) in waiters {
            for (_, sender) in senders {
                let _ = sender.send(Err(error.clone()));
            }
        }
        let idle = std::mem::take(
            &mut *self
                .idle_waiters
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner),
        );
        for (_, _, sender) in idle {
            let _ = sender.send(Err(error.clone()));
        }
    }

    /// Resolve one task's terminal waiters.
    pub(crate) fn resolve_task_waiters(
        &self,
        id: TaskId,
        result: Result<Arc<TaskRecord>, StorageError>,
    ) {
        let senders = self
            .task_waiters
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .remove(&id);
        if let Some(senders) = senders {
            for (_, sender) in senders {
                let _ = sender.send(result.clone());
            }
        }
    }

    /// Resolve idle waiters whose scope became idle (upstream `#settleIdle`).
    pub(crate) fn settle_idle(&self) {
        let mut idle = self
            .idle_waiters
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if idle.is_empty() {
            return;
        }
        let waiters = std::mem::take(&mut *idle);
        let mut remaining = Vec::with_capacity(waiters.len());
        for (token, scope, sender) in waiters {
            if self.idle(scope) {
                let _ = sender.send(Ok(()));
            } else {
                remaining.push((token, scope, sender));
            }
        }
        *idle = remaining;
    }
}
