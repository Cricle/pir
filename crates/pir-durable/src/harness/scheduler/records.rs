use super::*;

// ─── Record helpers ─────────────────────────────────────────────────────────

/// The checkpoint of a checkpoint-bearing state.
#[must_use]
pub fn checkpoint_of(state: &TaskState) -> &Value {
    match state {
        TaskState::Pending { checkpoint }
        | TaskState::Running { checkpoint }
        | TaskState::Waiting { checkpoint, .. }
        | TaskState::Sleeping { checkpoint, .. } => checkpoint,
        // `completing` and `terminal` carry an outcome, not a checkpoint.
        TaskState::Completing { .. } | TaskState::Terminal { .. } => &Value::Null,
    }
}

/// The record with `state`; memos and `restarts` disappear once an outcome is
/// decided (upstream `withState`).
#[must_use]
pub fn with_state(record: &TaskRecord, state: TaskState) -> TaskRecord {
    let mut next = record.clone();
    if state.is_terminal() || matches!(state, TaskState::Completing { .. }) {
        next.memos = None;
        next.restarts = None;
    }
    next.state = state;
    next
}

/// The record with an abort mark (upstream `withAbortMark`).
///
/// `restart` for an abandonment; no reason for a request, which replaces a
/// `restart` mark. The restart count starts over: it now counts cut-offs of the
/// abort handler.
#[must_use]
pub fn with_abort_mark(record: &TaskRecord, reason: Option<&str>) -> TaskRecord {
    let mut next = record.clone();
    next.abort_requested = true;
    next.abort_reason = reason.map(str::to_owned);
    next.restarts = None;
    next
}

/// The record without its restart count, as after task-committed progress.
#[must_use]
pub fn progressed(record: &TaskRecord) -> TaskRecord {
    let mut next = record.clone();
    next.restarts = None;
    next
}

/// Whether `record` sits at `limit` (spec §5.6), given an already-resolved
/// limit. An abort-marked task is never parked: the abort invocation must run.
///
/// Split out from [`SchedulerInner::parked`] so a caller that reads the host
/// settings once (the idle walk) reaches the same verdict as one that reads
/// them per record.
#[must_use]
pub(crate) fn parked_at_limit(record: &TaskRecord, limit: Option<u32>) -> bool {
    !record.abort_requested
        && limit.is_some_and(|limit| record.restarts.unwrap_or(0) >= i64::from(limit))
}

/// A live owner's durable cancellation intent (spec §5.4).
#[must_use]
pub fn cancellation_intent(record: &TaskRecord) -> bool {
    !record.state.is_terminal() && (record.abort_requested || failed_outcome(record))
}

/// Whether the record holds or ended with an outcome other than `completed`.
#[must_use]
pub fn failed_outcome(record: &TaskRecord) -> bool {
    match &record.state {
        TaskState::Completing { outcome } | TaskState::Terminal { outcome } => {
            !matches!(outcome, TaskOutcome::Completed { .. })
        }
        _ => false,
    }
}

/// Own memo entry only.
#[must_use]
pub fn memo_of(record: Option<&TaskRecord>, name: &str) -> Option<Value> {
    record.and_then(|record| record.memos.as_ref()?.get(name).cloned())
}

/// A `faulted` outcome with a message.
#[must_use]
pub fn faulted(message: impl Into<String>) -> TaskOutcome {
    TaskOutcome::Faulted {
        error: TaskOutcomeError {
            message: message.into(),
            detail: None,
        },
    }
}

/// A `faulted` outcome with a message and structured detail.
#[must_use]
pub fn faulted_with_detail(message: impl Into<String>, detail: Value) -> TaskOutcome {
    TaskOutcome::Faulted {
        error: TaskOutcomeError {
            message: message.into(),
            detail: Some(detail),
        },
    }
}

/// The message of an error value, rendered without any chance of failing.
#[must_use]
pub fn error_message(error: &(dyn std::error::Error + 'static)) -> String {
    error.to_string()
}

/// An `orphaned` outcome with a reason.
#[must_use]
pub fn orphaned(reason: impl Into<String>) -> TaskOutcome {
    TaskOutcome::Orphaned {
        reason: reason.into(),
    }
}

/// Structural equality of two JSON values.
#[must_use]
pub fn json_equal(left: &Value, right: &Value) -> bool {
    left == right
}

/// The message of a panic payload (Rust's "throw").
#[must_use]
pub fn panic_message(payload: Box<dyn std::any::Any + Send>) -> String {
    payload
        .downcast_ref::<&str>()
        .map(|text| (*text).to_owned())
        .or_else(|| payload.downcast_ref::<String>().cloned())
        .unwrap_or_else(|| "task handler panicked".to_owned())
}
