use super::*;

/// The scheduler's armed sleep timer and the harness-clock deadline it was
/// armed for.
pub(crate) struct ArmedTimer {
    pub(crate) at: i64,
    pub(crate) handle: TimerHandle,
}

impl SchedulerInner {
    /// No live non-background task in the scope (upstream `#idle`).
    pub(crate) fn idle(&self, conversation: Option<ConversationId>) -> bool {
        // The restart limit comes from a host callback, so read it ONCE here
        // rather than per live task: the walk below runs under the state lock,
        // and a settings closure has no business being called there N times.
        let limit = self.restart_limit();
        self.with_state(|state| {
            // A task whose chain is not loaded yet counts as inside unless its
            // walk up decides otherwise.
            for id in &state.unloaded {
                let Some(record) = state.live.get(id) else {
                    continue;
                };
                if record.background {
                    continue;
                }
                if in_scope(state, parent_of(node_of(record)), conversation) != Some(false) {
                    return false;
                }
            }
            let starts: Vec<ConversationId> = match conversation {
                Some(conversation) => vec![conversation],
                None => state.roots.iter().copied().collect(),
            };
            for start in starts {
                for item in walk_down(state, Node::Conversation(start), None, false, None) {
                    if item.node.background {
                        continue;
                    }
                    // A parked task is live but will never advance on its own:
                    // counting it as work in flight makes every `wait_for_idle`
                    // hang forever on a store the crash-loop guard tripped.
                    let Some(live) = item.live else {
                        continue;
                    };
                    if !parked_at_limit(&live, limit) {
                        return false;
                    }
                }
            }
            true
        })
    }

    // ─── Dispatch ───────────────────────────────────────────────────────────

    /// Mark scheduling dirty and start a drain pass.
    pub(crate) fn kick(self: &Arc<Self>) {
        if self.read_only {
            return;
        }
        self.schedule_wake();
        let start = self.with_state(|state| {
            state.dirty = true;
            if state.draining || !state.enabled || state.closing {
                return false;
            }
            state.draining = true;
            true
        });
        if start {
            let inner = self.clone();
            tokio::spawn(async move { inner.drain().await });
        }
    }

    /// Reserve and start eligible tasks until nothing is dirty.
    pub(crate) async fn drain(self: Arc<Self>) {
        loop {
            let run = self.with_state(|state| {
                if state.closing || !state.enabled || !state.dirty {
                    state.draining = false;
                    return false;
                }
                state.dirty = false;
                true
            });
            if !run {
                return;
            }
            match self.reserve().await {
                Ok(reservations) => {
                    for reservation in reservations {
                        self.start(reservation);
                    }
                }
                Err(error) => {
                    // fail_scheduling already clears `draining` along with
                    // `enabled`: doing it again here would be a second lock
                    // round-trip for a state the latch already fixed.
                    self.fail_scheduling(&error);
                    return;
                }
            }
        }
    }

    /// Start one reserved invocation off the line.
    pub(crate) fn start(self: &Arc<Self>, reservation: Reservation) {
        let inner = self.clone();
        let invocation = reservation.invocation.clone();
        let running = invocation.clone();
        let handle = tokio::spawn(async move {
            let result = match running.mode {
                InvocationMode::Run => inner.run(reservation).await,
                InvocationMode::Abort => inner.run_abort(reservation).await,
            };
            if let Err(message) = result {
                inner.report(
                    message,
                    ReportInfo::TaskError {
                        task: ReportTask {
                            id: running.id,
                            kind: running.kind.clone(),
                            conversation_id: running.conversation_id,
                        },
                        extension: running.extension.clone(),
                    },
                );
            }
            inner.end(&running);
            inner.kick();
        });
        invocation.set_join(handle);
        self.schedule_wake();
    }

    /// A scheduler commit failed: report it and stop scheduling for good.
    ///
    /// This is the failure rule (spec §10.1), not a defect: *any* storage
    /// error ends the Session — the first one wins, it is reported once as
    /// `session_failed`, admission stops, and every later call fails with
    /// `SessionFailed`. Nothing retries, because transients are the backend's
    /// job to absorb (the SQLite backend carries a 5 s `busy_timeout`; the
    /// JSONL backend poisons itself and requires a reopen) and a commit that
    /// was already admitted cannot be replayed safely. Reopening the Session is
    /// how a host recovers from what was committed.
    ///
    /// The scheduler therefore mirrors the session: it stops dispatching and
    /// never resumes on its own. `resume()` still flips `enabled`, but the
    /// session refuses the next commit anyway, so the latch staying set is a
    /// truthful mirror rather than a second gate.
    pub(crate) fn fail_scheduling(&self, error: &StorageError) {
        if self.failed.swap(true, Ordering::AcqRel) {
            return;
        }
        // `draining` is cleared here so the one-pass-per-failure invariant
        // holds even for the callers that do not clear it themselves; a
        // second failure returns early above and leaves it alone.
        self.with_state(|state| {
            state.enabled = false;
            state.draining = false;
        });
        self.report(error.to_string(), ReportInfo::SessionFailed);
    }

    /// Recompute the wake in the background (upstream `#scheduleWake`).
    pub(crate) fn schedule_wake(self: &Arc<Self>) {
        if self.wake_scheduled.swap(true, Ordering::AcqRel) {
            return;
        }
        let inner = self.clone();
        tokio::spawn(async move {
            inner.wake_scheduled.store(false, Ordering::Release);
            if inner.is_closing() {
                return;
            }
            let wake = inner.wake();
            if let Some(on_wake) = &inner.on_wake {
                let last = *inner
                    .last_wake
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                if last == Some(wake) {
                    return;
                }
                // Only a delivered wake counts: after a throw, the next change
                // or kick offers it again (upstream catches and reports it).
                match std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| on_wake(wake))) {
                    Ok(()) => {}
                    Err(payload) => {
                        inner.report(
                            panic_message(payload),
                            ReportInfo::HostError {
                                callback: HostCallback::OnWake,
                                task: None,
                            },
                        );
                        return;
                    }
                }
                *inner
                    .last_wake
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(wake);
            } else {
                let at = if inner.with_state(|state| state.enabled) {
                    wake.at
                } else {
                    None
                };
                inner.arm_timer(at);
            }
        });
    }

    /// Arm the foreground timer for the earliest sleep (upstream `#armTimer`).
    ///
    /// Wake snapshots are computed asynchronously, so an older snapshot can
    /// arrive after a newer one. The deadline is therefore part of the armed
    /// state: a LATER deadline never replaces an earlier one, and a `None`
    /// snapshot only cancels when the state still shows no future sleep.
    pub(crate) fn arm_timer(self: &Arc<Self>, at: Option<i64>) {
        let mut slot = self
            .timer
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        match at {
            Some(at) => {
                if slot.as_ref().is_some_and(|armed| armed.at <= at) {
                    // An equal or earlier wake already covers this one.
                    return;
                }
                if let Some(armed) = slot.take() {
                    armed.handle.cancel();
                }
                if self.is_closing() {
                    return;
                }
                let inner = self.clone();
                let delay = at.saturating_sub(self.now()).max(0);
                let handle = self.timers.foreground(
                    Arc::new(move || {
                        // Clear only OUR deadline: a newer arm may already have
                        // replaced this timer (an earlier `at` can win the race
                        // against a timer that is just firing).
                        {
                            let mut slot = inner
                                .timer
                                .lock()
                                .unwrap_or_else(std::sync::PoisonError::into_inner);
                            if slot.as_ref().is_some_and(|armed| armed.at == at) {
                                slot.take();
                            }
                        }
                        // Recheck the clock when it fires: a wake before `until`
                        // only arms it again.
                        inner.wake_due();
                        inner.kick();
                    }),
                    delay,
                );
                *slot = Some(ArmedTimer { at, handle });
            }
            None => {
                // A stale "nothing sleeps" snapshot must not cancel a timer a
                // newer snapshot armed. Re-confirm against the live index: a
                // task still sleeping past `now` needs its timer.
                let now = self.now();
                let still_needed = self.with_state(|state| {
                    state.sleeping.iter().any(|id| {
                        state.live.get(id).is_some_and(|record| {
                            !record.abort_requested
                                && matches!(
                                    record.state,
                                    TaskState::Sleeping { until, .. } if until > now
                                )
                        })
                    })
                });
                if still_needed {
                    return;
                }
                if let Some(armed) = slot.take() {
                    armed.handle.cancel();
                }
            }
        }
    }

    /// Make every sleeping task whose time has come a candidate (upstream
    /// `#wakeDue`).
    pub(crate) fn wake_due(self: &Arc<Self>) {
        let now = self.now();
        let due: Vec<TaskId> = self.with_state(|state| {
            state
                .sleeping
                .iter()
                .filter(|id| {
                    state
                        .live
                        .get(id)
                        .is_some_and(|record| !not_due(record, now))
                })
                .copied()
                .collect()
        });
        if due.is_empty() {
            return;
        }
        self.with_state(|state| {
            for id in due {
                state.runnable.insert(id);
            }
        });
    }

    /// Queue a reconcile pass off the line (upstream `#scheduleReconcile`).
    pub(crate) fn schedule_reconcile(self: &Arc<Self>) {
        self.request_reconcile();
    }

    /// Queue a reconcile pass from any scheduler handle.
    pub(crate) fn request_reconcile(self: &Arc<Self>) {
        let start = self.with_state(|state| {
            if state.reconcile_scheduled || state.closing {
                return false;
            }
            state.reconcile_scheduled = true;
            true
        });
        if !start {
            return;
        }
        let inner = self.clone();
        tokio::spawn(async move {
            inner.with_state(|state| state.reconcile_scheduled = false);
            inner.reconcile().await;
        });
    }

    /// End an invocation (upstream `#end`).
    ///
    /// The invocation's runtime operations reject from now on, its signal
    /// aborts, its watches stop, and its task becomes a reservation candidate
    /// again.
    pub(crate) fn end(&self, invocation: &Invocation) {
        if invocation.ended() {
            return;
        }
        // One invocation per task, so the map entry for this id is this
        // invocation's; `finish` is idempotent either way.
        self.with_state(|state| {
            state.invocations.remove(&invocation.id);
            if state.live.contains_key(&invocation.id) {
                state.runnable.insert(invocation.id);
            }
        });
        invocation.finish();
    }

    /// The `Wake` value (spec §5.6).
    pub(crate) fn wake(&self) -> Wake {
        reconcile::wake(self)
    }
}
