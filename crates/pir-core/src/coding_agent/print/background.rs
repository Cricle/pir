use super::*;

impl PrintBackground {
    /// Build the surface for one print invocation: the registry, the delivery
    /// over the print host's shared session (an ephemeral run's `None` storage
    /// simply persists nothing) and extension handle, the follow-up channel,
    /// and the completion recorder.
    pub fn new(
        session: SharedSession,
        extensions: Option<crate::extensions::ExtensionHandle>,
    ) -> Arc<Self> {
        let events = Arc::new(crate::agent_session::SessionEventHandlers::new());
        let reports: Arc<std::sync::Mutex<Vec<SessionEvent>>> =
            Arc::new(std::sync::Mutex::new(Vec::new()));
        {
            let reports = Arc::clone(&reports);
            events
                .write()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .push(Arc::new(move |event: SessionEvent| {
                    // Only completions are recorded: the delivery emits
                    // nothing else on this list, and the print host has no
                    // other session-event source.
                    if matches!(event, SessionEvent::BackgroundToolEnd { .. }) {
                        reports
                            .lock()
                            .unwrap_or_else(std::sync::PoisonError::into_inner)
                            .push(event);
                    }
                }));
        }
        // The host's persistence leg of the delivery: append the framed
        // `backgroundToolResult` custom entry to the shared session manager.
        // A `--no-session` run (`None` inside the lock) keeps no transcript —
        // then the recorded event is the only delivery surface, exactly like
        // the session's store-less path.
        let persist = Some(print_background_persist(Arc::clone(&session)));
        let follow_up = BackgroundFollowUpChannel::new();
        let registry = Arc::new(BackgroundRegistry::new(DEFAULT_BACKGROUND_CALL_LIMIT));
        let state = Arc::new(AtomicU8::new(SESSION_IDLE));
        let delivery = BackgroundDelivery::new(
            persist,
            Arc::clone(&events),
            follow_up.inbox(),
            Arc::clone(&state),
            extensions,
            // Print owns its runtime outright (no shared child fallback).
            Arc::new(AtomicBool::new(true)),
        );
        Arc::new(Self {
            registry,
            delivery,
            follow_up,
            state,
            events,
            reports,
        })
    }

    /// Install the detach sink and the completion follow-up channel on one
    /// prompt run's deps. Called by `run_print` for every prompt of the
    /// invocation (and by tests that drive the loop themselves), so a
    /// `background: true` call is adopted by this host's registry instead of
    /// running inline.
    pub fn install(&self, deps: &mut LoopDeps) {
        deps.scheduler = deps.scheduler.clone().with_detach(background_sink(
            Arc::clone(&self.registry),
            self.delivery.clone(),
        ));
        // This invocation's commit tracker: the placeholder gates (A1) and the
        // tool-batch barrier (B1) belong to THIS host's registry, never to the
        // process, so the completion can only land at a batch boundary of the
        // run that owns it.
        deps.commit_tracker = Some(self.registry.commit_tracker());
        // The print host has no interactive user follow-ups; its only
        // follow-up source is detached background completions.
        deps.follow_up = None;
        deps.background_follow_up = Some(self.follow_up.follow_up_fn());
    }

    /// Claim the run state for one prompt run: a completion settling from now
    /// on is injected into the live loop's next turn boundary (the session's
    /// §2.4.2 route). Without the claim (between prompts, after the last
    /// prompt) the completion still persists and reports, but never reaches a
    /// running turn — there is none.
    pub fn begin_run(&self) {
        self.state.store(SESSION_RUNNING, Ordering::SeqCst);
    }

    /// Release the run claim ([`Self::begin_run`]'s counterpart).
    pub fn end_run(&self) {
        self.state.store(SESSION_IDLE, Ordering::SeqCst);
    }

    /// The in-flight calls (registry snapshot), in registration order.
    pub fn calls(&self) -> Vec<BackgroundCallStatus> {
        self.registry.statuses()
    }

    /// How many calls are in flight right now.
    pub fn call_count(&self) -> usize {
        self.registry.len()
    }

    /// Whether a background completion is queued for the run's next turn
    /// boundary. Feeds the `pending_messages` half of `context.canContinue`
    /// for `turn_end` and `agent_before_settle` (the session host reads its
    /// steering/follow-up queues there; print's only follow-up source is
    /// detached background completions).
    pub async fn has_pending_follow_up(&self) -> bool {
        crate::agent_session::background_follow_up_pending(&self.follow_up).await
    }

    /// Every completion the host observed, in settle order (public for the
    /// text surface and tests/).
    pub fn reports(&self) -> Vec<SessionEvent> {
        self.reports
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
    }

    /// Subscribe the `--mode json` frame stream: every completion is written
    /// to stdout immediately as its `background_tool_end` wire event (the
    /// exact shape the RPC host forwards — `SessionEvent` →
    /// `session_event_to_json`), in settle order, like every other print-mode
    /// event line.
    pub fn stream_events_as_json(&self) {
        self.events
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .push(Arc::new(|event: SessionEvent| {
                crate::coding_agent::json::print_session_event(&event);
            }));
    }

    /// Wait until every background call has finished delivering, or `budget`
    /// elapses. Returns whether the host drained inside the budget.
    pub async fn wait_for_idle(&self, budget: std::time::Duration) -> bool {
        self.registry.wait_for_idle(budget).await
    }

    /// The exit-time settle: wait up to `budget` for the calls that outlived
    /// the last prompt; what is still running is aborted (with
    /// [`BACKGROUND_ABORT_GRACE`] for the cancellation to take effect) and
    /// reported through the returned [`BackgroundExit`]. The caller owns the
    /// user-facing diagnostics (stderr + the json abort frames) — the decision
    /// stays here, the I/O stays with `run_print`.
    ///
    /// The wait covers a settled call's DELIVERY too (the registry's
    /// `in_flight` counts a reservation until the completion task finished
    /// persisting/injecting), so the returned
    /// [`BackgroundExit::undelivered`] is the last honesty check: a delivery
    /// that outlived both the budget and the abort grace is reported instead
    /// of exiting silently with a half-written result.
    pub async fn settle(&self, budget: std::time::Duration) -> BackgroundExit {
        if self.registry.wait_for_idle(budget).await {
            return BackgroundExit {
                timed_out: false,
                aborted: Vec::new(),
                undelivered: 0,
            };
        }
        let aborted = self.registry.statuses();
        self.registry.abort_all();
        let _ = self.registry.wait_for_idle(BACKGROUND_ABORT_GRACE).await;
        BackgroundExit {
            timed_out: !aborted.is_empty(),
            aborted,
            // Entries are already settle-free once their call completed (the
            // delivery takes the entry BEFORE persisting), so a nonzero count
            // here means a completion task is still mid-delivery — there is
            // no call left to abort, only a result to report as unfinished.
            undelivered: self.registry.in_flight(),
        }
    }

    /// Abort every in-flight call without waiting for completions (the
    /// terminal-error exit path: the run failed and its caller gets an error
    /// instead of a text payload, so waiting for results serves nobody). The
    /// aborted calls are returned for the caller's diagnostics; their
    /// deliveries are suppressed by the registry like every abort.
    pub async fn abort_in_flight(&self) -> Vec<BackgroundCallStatus> {
        let aborted = self.registry.statuses();
        self.registry.abort_all();
        let _ = self.registry.wait_for_idle(BACKGROUND_ABORT_GRACE).await;
        aborted
    }
}
