use super::*;

// ─── Document watch ─────────────────────────────────────────────────────────

/// Drives one [`CommittedWatch`]'s frame queue off the session's mutation line.
///
/// A commit listener runs synchronously on the line, so it must only append to
/// the watch core and wake this loop; it never calls `CommittedWatch::drain`
/// itself. Exactly one delivery task exists per watch and it is the only
/// drainer, which is what keeps callbacks serialized and frames in commit
/// order. [`Notify`] coalesces wakes: a wake that arrives while a pass runs
/// leaves one permit for the next pass, and that pass drains the whole queue.
pub(in crate::harness::engine) struct WatchDelivery {
    pub(in crate::harness::engine) watch: CommittedWatch,
    pub(in crate::harness::engine) signal: Notify,
    /// The runtime the delivery task is spawned on. `None` only when the watch
    /// was built outside a tokio runtime; `wake` then drains inline, the only
    /// delivery available without a task.
    pub(in crate::harness::engine) handle: Option<tokio::runtime::Handle>,
    /// The harness that owns this watch. The delivery task holds only a weak
    /// handle, so a dropped `Harness` cannot be kept alive by a parked watch.
    pub(in crate::harness::engine) owner: Weak<Inner>,
    /// Closes when the owning `Inner` is dropped; the delivery loop selects on
    /// it so a parked task wakes and exits even though no watch signal fires.
    pub(in crate::harness::engine) liveness: tokio::sync::watch::Receiver<()>,
    /// Reports a contained listener panic, like the commit-listener policy
    /// (`run_contained`) the watch used before delivery moved off the line.
    pub(in crate::harness::engine) report: Report,
    /// Serializes every drain, including the one `CommittedWatch::start` runs
    /// internally, so an explicit [`DocumentWatch::start`] can never overlap a
    /// delivery pass.
    pub(in crate::harness::engine) draining: std::sync::Mutex<()>,
}

impl WatchDelivery {
    pub(in crate::harness::engine) fn new(
        watch: CommittedWatch,
        report: Report,
        owner: Weak<Inner>,
        liveness: tokio::sync::watch::Receiver<()>,
    ) -> Self {
        Self {
            watch,
            signal: Notify::new(),
            handle: tokio::runtime::Handle::try_current().ok(),
            owner,
            liveness,
            report,
            draining: std::sync::Mutex::new(()),
        }
    }

    /// Drain the watch under the delivery lock.
    pub(in crate::harness::engine) fn drain(&self) {
        let _guard = self
            .draining
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        self.watch.drain();
    }

    /// Start the delivery loop.
    ///
    /// Called only after the listener is installed and [`CommittedWatch::start`]
    /// has drained the initial prefix, so its synchronous drain can never
    /// overlap the loop.
    pub(in crate::harness::engine) fn start(self: &Arc<Self>) {
        let Some(handle) = &self.handle else {
            return;
        };
        let delivery = Arc::clone(self);
        drop(handle.spawn(async move {
            delivery.run().await;
        }));
    }

    /// Wake the loop: frames were queued, or the watch ended.
    ///
    /// `notify_one` stores a permit when the loop is not parked, so a wake
    /// cannot be lost between a pass finishing and the next `notified().await`.
    pub(in crate::harness::engine) fn wake(&self) {
        if self.handle.is_some() {
            self.signal.notify_one();
        } else {
            self.drain();
        }
    }

    /// Wake a parked delivery task after the watch ended, without draining.
    ///
    /// `stop` may run from inside the listener, where a nested drain would try
    /// to re-lock the listener slot; in the no-task fallback there is nothing
    /// to wake either.
    pub(in crate::harness::engine) fn notify_stop(&self) {
        if self.handle.is_some() {
            self.signal.notify_one();
        }
    }

    /// Deliver queued frames one at a time until the watch ends or its Harness
    /// is dropped.
    pub(in crate::harness::engine) async fn run(self: Arc<Self>) {
        loop {
            if self.owner.upgrade().is_none() || self.ended() {
                return;
            }
            let mut liveness = self.liveness.clone();
            tokio::select! {
                _ = self.signal.notified() => {}
                changed = liveness.changed() => {
                    // The sender is dropped with the owning `Inner`. `changed`
                    // also returns `Err` if the Harness disappeared before the
                    // task reached this select.
                    if changed.is_err() || self.owner.upgrade().is_none() {
                        return;
                    }
                }
            }
            if self.owner.upgrade().is_none() {
                return;
            }
            // This task is the only drainer after `start`; `drain` pops FIFO
            // under the core lock and invokes the listener outside it. Frames
            // queued during the pass stay queued for the next wake.
            //
            // A panicking host listener is contained exactly as the old
            // synchronous commit listener was: the frame it was handling is
            // lost and the watch stays live for later frames.
            if let Err(payload) =
                std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| self.drain()))
            {
                let message = payload
                    .downcast_ref::<&str>()
                    .map(|text| (*text).to_owned())
                    .or_else(|| payload.downcast_ref::<String>().cloned())
                    .unwrap_or_else(|| "document watch listener panicked".to_owned());
                (self.report)(&message);
            }
        }
    }

    /// Whether the watch ended (stop, retirement, listener failure, or close).
    pub(in crate::harness::engine) fn ended(&self) -> bool {
        self.watch
            .core()
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .ended()
            .is_some()
    }
}

/// The shared stop state of a [`DocumentWatch`] and its clones.
///
/// Keeping the subscription and the close reason here, rather than in each
/// clone, makes explicit `stop()` and the last-handle `Drop` idempotent.
pub(in crate::harness::engine) struct WatchStop {
    pub(in crate::harness::engine) stopped: AtomicBool,
    pub(in crate::harness::engine) session: Session,
    pub(in crate::harness::engine) subscription: u64,
    /// Id of this watch's close listener in the removable close registry.
    pub(in crate::harness::engine) close_listener: u64,
    pub(in crate::harness::engine) watch: CommittedWatch,
    pub(in crate::harness::engine) delivery: Arc<WatchDelivery>,
    pub(in crate::harness::engine) cancel: std::sync::Mutex<Option<tokio::task::JoinHandle<()>>>,
}

impl WatchStop {
    pub(in crate::harness::engine) fn stop_with(&self, reason: WatchEnd) {
        if !self.stopped.swap(true, Ordering::AcqRel) {
            // Remove the close listener first: once this watch is stopped, a
            // later close must not run its listener, and the listener must not
            // keep the watch state alive after this handle is gone. Unknown
            // ids are ignored, so stopping twice stays idempotent.
            self.session.unsubscribe_close(self.close_listener);
            self.session.unsubscribe_commits(self.subscription);
            self.watch.stop(reason);
            // A parked delivery task would otherwise wait forever on a watch
            // that can never wake it again.
            self.delivery.notify_stop();
        }
        // Always take the cancellation task: close/cancellation may have won
        // the race with installing it, and a later stop must still abort it.
        if let Some(task) = self
            .cancel
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .take()
        {
            task.abort();
        }
    }

    pub(in crate::harness::engine) fn stop(&self) {
        self.stop_with(WatchEnd::Stopped);
    }
}

/// A serialized exact-frame watch over one document incarnation.
///
/// Mirrors [`runtime::DocumentWatch`](crate::harness::scheduler::runtime::DocumentWatch)
/// but is owned by the harness rather than a task invocation, so a host can
/// watch a document outside any task.
///
/// Delivery is serialized by the watch's delivery task: the listener never
/// runs on the session's mutation line after `watch_doc` returns. Dropping the
/// last handle stops the watch and its delivery task.
pub struct DocumentWatch {
    pub(in crate::harness::engine) watch: CommittedWatch,
    pub(in crate::harness::engine) delivery: Arc<WatchDelivery>,
    pub(in crate::harness::engine) stop: Arc<WatchStop>,
    /// Number of live `DocumentWatch` handles; the last one stops the watch.
    pub(in crate::harness::engine) handles: Arc<AtomicUsize>,
}

impl Clone for DocumentWatch {
    fn clone(&self) -> Self {
        self.handles.fetch_add(1, Ordering::Relaxed);
        Self {
            watch: self.watch.clone(),
            delivery: self.delivery.clone(),
            stop: self.stop.clone(),
            handles: self.handles.clone(),
        }
    }
}

impl std::fmt::Debug for DocumentWatch {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("DocumentWatch")
            .field("stopped", &self.is_stopped())
            .finish_non_exhaustive()
    }
}

impl Drop for DocumentWatch {
    fn drop(&mut self) {
        if self.handles.fetch_sub(1, Ordering::AcqRel) == 1 {
            self.stop.stop();
        }
    }
}

impl DocumentWatch {
    /// The newest committed value, or `None` after retirement.
    #[must_use]
    pub fn value(&self) -> Option<JsonObject> {
        self.watch
            .core()
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .value()
            .cloned()
    }

    /// Whether the watch was stopped or ended.
    #[must_use]
    pub fn is_stopped(&self) -> bool {
        self.stop.stopped.load(Ordering::Acquire)
            || self
                .watch
                .core()
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .ended()
                .is_some()
    }

    /// Install the sole listener (upstream `WatchHandle.start`).
    ///
    /// The current undelivered prefix is drained on the calling thread;
    /// [`CommittedWatch`] offers no install-without-drain. Later frames are
    /// delivered by the watch's delivery task, never on the mutation line.
    /// Returning `false` ends the watch.
    pub fn start(&self, listener: impl Fn(&JsonObject) -> bool + Send + Sync + 'static) {
        let _guard = self
            .delivery
            .draining
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        self.watch.start(move |frame| match &frame.value {
            Some(value) => listener(value),
            None => false,
        });
    }

    /// Stop the watch. Idempotent, including across clones.
    pub fn stop(&self) {
        self.stop.stop();
    }
}
