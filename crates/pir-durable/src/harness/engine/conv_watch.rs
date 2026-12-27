use super::*;

// ─── Conversation watch ─────────────────────────────────────────────────────

/// One observed revision of a conversation (upstream `WatchHandle` frame).
#[derive(Clone, Debug)]
pub struct ConversationFrame {
    /// The immutable revision.
    pub value: Arc<ConversationView>,
    /// The exact operation batch that produced it.
    pub ops: Vec<Op>,
    /// The frame's context, without the producer's cancellation.
    pub context: Context,
}

/// A conversation-watch listener; returning `false` ends the watch.
pub(crate) type ConversationWatchListener =
    dyn Fn(ConversationFrame) -> bool + Send + Sync + 'static;

/// The view observer that queues exact frames for [`ConversationWatch`].
pub(crate) struct ConversationWatchObserver {
    pub(crate) current: Mutex<Option<Arc<ConversationView>>>,
    pub(crate) pending: Mutex<Vec<ConversationFrame>>,
    pub(crate) ended: Mutex<Option<WatchEnd>>,
    pub(crate) listener: Mutex<Option<Box<ConversationWatchListener>>>,
    /// Releases the mount registration when the watch ends itself (a listener
    /// returning `false`, close, or cancellation). Bound after `attach`.
    pub(crate) release: Mutex<Option<Detach>>,
    /// Single-flight delivery guard: only one thread runs the listener, so a
    /// reentrant `start`/`advance` queues work for the active drain instead of
    /// running a second delivery loop over the same frame.
    pub(crate) draining: AtomicBool,
}

impl ConversationWatchObserver {
    pub(crate) fn new(value: &ConversationView) -> Self {
        Self {
            current: Mutex::new(Some(Arc::new(value.clone()))),
            pending: Mutex::new(Vec::new()),
            ended: Mutex::new(None),
            listener: Mutex::new(None),
            release: Mutex::new(None),
            draining: AtomicBool::new(false),
        }
    }

    pub(crate) fn lock<T>(mutex: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
        mutex
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    pub(crate) fn start(&self, listener: Box<ConversationWatchListener>) {
        {
            let mut slot = Self::lock(&self.listener);
            if Self::lock(&self.ended).is_some() {
                return;
            }
            *slot = Some(listener);
        }
        self.drain();
    }

    pub(crate) fn next_frame(&self) -> Option<ConversationFrame> {
        let mut pending = Self::lock(&self.pending);
        if pending.is_empty() {
            None
        } else {
            Some(pending.remove(0))
        }
    }

    pub(crate) fn end(&self, reason: WatchEnd) {
        {
            let mut ended = Self::lock(&self.ended);
            if ended.is_some() {
                return;
            }
            *ended = Some(reason);
        }
        Self::lock(&self.pending).clear();
        // Released outside every other lock: detaching re-enters the view's
        // shared state and the mount.
        let release = Self::lock(&self.release).take();
        if let Some(release) = release {
            release.detach();
        }
    }

    /// Bind the mount registration this observer releases when it ends.
    pub(crate) fn bind_release(&self, release: Detach) {
        if Self::lock(&self.ended).is_some() {
            release.detach();
            return;
        }
        let mut slot = Self::lock(&self.release);
        if Self::lock(&self.ended).is_some() {
            drop(slot);
            release.detach();
            return;
        }
        *slot = Some(release);
    }

    pub(crate) fn ended(&self) -> Option<WatchEnd> {
        Self::lock(&self.ended).clone()
    }

    /// Deliver pending frames to the listener, one at a time.
    ///
    /// The listener is temporarily taken out of its slot while it runs, so a
    /// callback may call `start` (replace the listener), `stop`, or advance the
    /// view without deadlocking on the slot lock. `draining` keeps delivery
    /// single-flight: a reentrant call only leaves its frame queued for the
    /// active loop, so the same frame is never delivered twice.
    pub(crate) fn drain(&self) {
        if self.draining.swap(true, Ordering::AcqRel) {
            return;
        }
        /// Resets the single-flight flag even when a listener panics.
        struct DrainGuard<'a>(&'a AtomicBool);
        impl Drop for DrainGuard<'_> {
            fn drop(&mut self) {
                self.0.store(false, Ordering::Release);
            }
        }
        let _guard = DrainGuard(&self.draining);
        loop {
            if self.ended().is_some() {
                break;
            }
            let listener = Self::lock(&self.listener).take();
            let Some(listener) = listener else {
                break;
            };
            // Consume the frame BEFORE running the listener. The listener may
            // reentrantly `advance`; when that fills the pending queue it
            // collapses the suffix into a new replacement frame. Removing the
            // delivered frame afterwards by position would then drop that
            // replacement (or the frame a competing `next_frame` returned).
            let Some(frame) = self.next_frame() else {
                // No work after all: put the listener back unless a reentrant
                // `start`/`end` already replaced it.
                if self.ended().is_none() {
                    let mut slot = Self::lock(&self.listener);
                    if slot.is_none() {
                        *slot = Some(listener);
                    }
                }
                break;
            };
            let keep_going = listener(frame);
            // A reentrant `start` may have installed a replacement; only
            // restore the old listener when the slot is still empty. After an
            // `end` the listener is dropped instead of being restored.
            if self.ended().is_none() {
                let mut slot = Self::lock(&self.listener);
                if slot.is_none() {
                    *slot = Some(listener);
                }
            }
            if !keep_going {
                self.end(WatchEnd::Stopped);
                break;
            }
        }
    }
}

impl ViewObserver for ConversationWatchObserver {
    fn advance(&self, value: &ConversationView, ops: &[Op], context: &Context) {
        if Self::lock(&self.ended).is_some() {
            return;
        }
        let value = Arc::new(value.clone());
        {
            let mut pending = Self::lock(&self.pending);
            if pending.len() >= MAX_PENDING_WATCH_FRAMES {
                // Collapse the undelivered suffix into one root replacement
                // built from this newest revision.
                let root = serde_json::json!({
                    "conversation": &value.conversation,
                    "entries": value.entries.as_ref(),
                    "docs": value.docs.as_ref(),
                });
                pending.clear();
                pending.push(ConversationFrame {
                    value: value.clone(),
                    ops: vec![Op::Replace(root)],
                    context: context.clone(),
                });
            } else {
                pending.push(ConversationFrame {
                    value: value.clone(),
                    ops: ops.to_vec(),
                    context: context.clone(),
                });
            }
        }
        *Self::lock(&self.current) = Some(value);
        self.drain();
    }

    fn close_session(&self, failure: Option<&StorageError>) {
        self.end(match failure {
            Some(error) => WatchEnd::SessionFailed(error.clone()),
            None => WatchEnd::SessionClosed,
        });
    }
}

/// A serialized exact-frame watch of one conversation (upstream
/// `ConversationWatch`).
///
/// Dropping the last handle stops the watch and releases its mount
/// registration.
pub struct ConversationWatch {
    pub(crate) observer: Arc<ConversationWatchObserver>,
    pub(crate) detach: Detach,
    pub(crate) stopped: AtomicBool,
    /// The task awaiting this watch's acquisition-context cancellation, when
    /// one was installed.
    pub(crate) cancel: Mutex<Option<tokio::task::JoinHandle<()>>>,
}

impl Drop for ConversationWatch {
    fn drop(&mut self) {
        self.stop();
    }
}

impl ConversationWatch {
    pub(crate) fn new(
        attached: AttachedView<ConversationWatchObserver>,
        context: &Context,
    ) -> Result<Self, HarnessError> {
        let observer = attached.observer;
        let detach = attached.detach;
        observer.bind_release(detach.clone());
        let handle = Self {
            observer,
            detach,
            stopped: AtomicBool::new(false),
            cancel: Mutex::new(None),
        };
        if context.is_aborted() {
            handle.stop();
            return Err(HarnessError::Invalid(
                "The watch context was aborted".to_owned(),
            ));
        }
        if let Some(signal) = context.signal().cloned() {
            if let Ok(runtime) = tokio::runtime::Handle::try_current() {
                let observer = Arc::downgrade(&handle.observer);
                let task = runtime.spawn(async move {
                    signal.cancelled().await;
                    if let Some(observer) = observer.upgrade() {
                        observer.end(WatchEnd::Cancelled);
                    }
                });
                *handle
                    .cancel
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(task);
            }
        }
        Ok(handle)
    }

    /// The newest revision.
    #[must_use]
    pub fn value(&self) -> Option<Arc<ConversationView>> {
        ConversationWatchObserver::lock(&self.observer.current).clone()
    }

    /// Why the watch ended, if it did.
    #[must_use]
    pub fn ended(&self) -> Option<WatchEnd> {
        self.observer.ended()
    }

    /// Whether the watch was stopped or ended.
    #[must_use]
    pub fn is_stopped(&self) -> bool {
        self.stopped.load(Ordering::Acquire) || self.observer.ended().is_some()
    }

    /// Install the frame listener (upstream `WatchHandle.start`). Returning
    /// `false` ends the watch.
    pub fn start(&self, listener: impl Fn(ConversationFrame) -> bool + Send + Sync + 'static) {
        self.observer.start(Box::new(listener));
    }

    /// The next undelivered frame, if any.
    pub fn next_frame(&self) -> Option<ConversationFrame> {
        self.observer.next_frame()
    }

    /// Stop the watch. Idempotent.
    pub fn stop(&self) {
        if self.stopped.swap(true, Ordering::AcqRel) {
            return;
        }
        if let Some(task) = self
            .cancel
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .take()
        {
            task.abort();
        }
        self.observer.end(WatchEnd::Stopped);
        self.detach.detach();
    }
}
