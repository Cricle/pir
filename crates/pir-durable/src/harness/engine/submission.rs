use super::*;

// ─── Submission waiters and handle ──────────────────────────────────────────

/// Parked `wait()` calls, keyed by submission.
#[derive(Default)]
pub(crate) struct WaiterRegistry {
    pub(crate) pending: HashMap<SubmissionId, Vec<(u64, oneshot::Sender<SubmissionRecord>)>>,
    pub(crate) closed: bool,
}

/// The submission-waiter registry of one harness.
///
/// Registration and settlement both happen on the session's mutation line
/// (registration in a read-on-line job, settlement in an internal commit
/// listener), so a settlement can never fall between a read of the record and
/// the registration of a wait.
#[derive(Default)]
pub(crate) struct SubmissionWaiters {
    pub(crate) state: Mutex<WaiterRegistry>,
    pub(crate) next: AtomicU64,
}

impl SubmissionWaiters {
    /// Register `sender`; `None` when the session is already closing.
    pub(crate) fn register(
        &self,
        id: SubmissionId,
        sender: oneshot::Sender<SubmissionRecord>,
    ) -> Option<u64> {
        let mut state = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if state.closed {
            return None;
        }
        let token = self.next.fetch_add(1, Ordering::AcqRel);
        state.pending.entry(id).or_default().push((token, sender));
        Some(token)
    }

    /// Withdraw one registration (a cancelled wait).
    pub(crate) fn cancel(&self, id: SubmissionId, token: u64) {
        let mut state = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(waiters) = state.pending.get_mut(&id) {
            waiters.retain(|(candidate, _)| *candidate != token);
            if waiters.is_empty() {
                state.pending.remove(&id);
            }
        }
    }

    /// Settle every wait for `record`; a no-op for a non-terminal record.
    pub(crate) fn resolve(&self, record: SubmissionRecord) {
        let waiters = {
            let mut state = self
                .state
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            state.pending.remove(&record.id)
        };
        if let Some(waiters) = waiters {
            for (_, sender) in waiters {
                let _ = sender.send(record.clone());
            }
        }
    }

    /// Reject every parked wait: closing drops the senders.
    pub(crate) fn close(&self) {
        let mut state = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        state.closed = true;
        state.pending.clear();
    }
}

/// What [`Submission::abort`] did (upstream `"aborted" | "already_placed" |
/// "settled"`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SubmissionAbortResult {
    /// A queued submission was settled `unanswered` and removed from the
    /// inbox.
    Aborted,
    /// The submission was already placed in the transcript; nothing changed.
    AlreadyPlaced,
    /// The submission was already terminal; nothing changed.
    Settled,
}

impl SubmissionAbortResult {
    /// The upstream wire value.
    #[must_use]
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Aborted => "aborted",
            Self::AlreadyPlaced => "already_placed",
            Self::Settled => "settled",
        }
    }
}

/// Awaitable host object for one durably admitted submission (upstream
/// `Submission`).
///
/// [`Harness::submit`] keeps returning the committed record for compatibility;
/// [`Harness::submit_handle`] and [`Harness::submission_handle`] return this
/// handle. A handle is stateless: it reads the committed record on every call,
/// so comparing handles by [`Submission::id`] is enough.
#[derive(Clone)]
pub struct Submission {
    pub(crate) harness: Harness,
    pub(crate) id: SubmissionId,
}

impl std::fmt::Debug for Submission {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Submission").field("id", &self.id).finish()
    }
}

impl Submission {
    pub(crate) fn new(harness: Harness, id: SubmissionId) -> Self {
        Self { harness, id }
    }

    /// The submission identifier.
    #[must_use]
    pub fn id(&self) -> SubmissionId {
        self.id
    }

    /// The harness this submission belongs to.
    #[must_use]
    pub fn harness(&self) -> &Harness {
        &self.harness
    }

    /// The committed record; an error when the submission does not exist.
    pub async fn status(&self, context: &Context) -> Result<SubmissionRecord, HarnessError> {
        self.harness.assert_usable()?;
        match self
            .harness
            .inner
            .session
            .submission(self.id, context)
            .await?
        {
            Some(record) => Ok(record),
            None => Err(HarnessError::Invalid(format!(
                "Submission {} does not exist",
                self.id
            ))),
        }
    }

    /// Resolve once the submission is terminal (`done` or `unanswered`).
    ///
    /// Asking for a wait enables task scheduling, as upstream does: a queued
    /// submission only settles when the run that consumes it makes progress.
    pub async fn wait(&self, context: Context) -> Result<SubmissionRecord, HarnessError> {
        self.harness.assert_usable()?;
        self.harness.inner.scheduler.try_resume()?;
        let id = self.id;
        let waiters = self.harness.inner.submission_waiters.clone();
        let read_context = context.clone();
        let (sender, receiver) = oneshot::channel();
        let outcome = self
            .harness
            .inner
            .session
            .handle()
            .read_on_line(move |state| {
                Box::pin(async move {
                    let storage = state.storage.storage();
                    let record = state
                        .storage
                        .read(&read_context, storage.submission(id))
                        .await?;
                    let Some(record) = record else {
                        return Err(StorageError::invalid(format!(
                            "Submission {id} does not exist"
                        )));
                    };
                    let outcome = if is_settled(&record) {
                        WaitOutcome::Settled(record)
                    } else {
                        match waiters.register(id, sender) {
                            Some(token) => WaitOutcome::Registered(token),
                            None => WaitOutcome::Closed,
                        }
                    };
                    Ok(Box::new(outcome) as JobValue)
                })
            })
            .await?;
        match outcome {
            WaitOutcome::Settled(record) => Ok(record),
            WaitOutcome::Closed => Err(HarnessError::Closed),
            WaitOutcome::Registered(token) => {
                let waiters = self.harness.inner.submission_waiters.clone();
                let cancelled = async {
                    match context.signal() {
                        Some(signal) => signal.cancelled().await,
                        None => std::future::pending::<()>().await,
                    }
                };
                tokio::select! {
                    received = receiver => {
                        match received {
                            Ok(record) => Ok(record),
                            Err(_) => {
                                waiters.cancel(id, token);
                                Err(HarnessError::Closed)
                            }
                        }
                    }
                    _ = cancelled => {
                        waiters.cancel(id, token);
                        Err(HarnessError::Invalid(
                            "The wait context was aborted".to_owned(),
                        ))
                    }
                }
            }
        }
    }

    /// Withdraw a queued submission (upstream `Submission.abort`).
    ///
    /// A queued submission is settled `unanswered` with reason `aborted` and
    /// its inbox item is removed in the same commit. A placed input and a
    /// terminal submission are reported unchanged.
    pub async fn abort(&self, context: Context) -> Result<SubmissionAbortResult, HarnessError> {
        let id = self.id;
        self.harness
            .abort_submission(id, context, None)
            .await?
            .ok_or_else(|| HarnessError::Invalid(format!("Submission {id} does not exist")))
    }
}

/// Whether a submission can no longer change.
pub(crate) fn is_settled(record: &SubmissionRecord) -> bool {
    matches!(
        record.status,
        SubmissionStatus::Done | SubmissionStatus::Unanswered
    )
}

/// What one `wait` registration produced.
pub(crate) enum WaitOutcome {
    /// The submission was already terminal.
    Settled(SubmissionRecord),
    /// A waiter was registered under this token.
    Registered(u64),
    /// The session is closing; no waiter can settle.
    Closed,
}
