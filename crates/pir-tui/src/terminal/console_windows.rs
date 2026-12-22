use super::*;

/// See [`BatchWaitStep`]. `console_pending` is the console input queue depth,
/// `worker_pending` the worker channel's wake flag, `expired` whether the
/// waiter's deadline has passed.
#[doc(hidden)]
pub fn batch_wait_step(
    console_pending: usize,
    worker_pending: bool,
    expired: bool,
) -> BatchWaitStep {
    if console_pending > 0 {
        return BatchWaitStep::Ready;
    }
    if worker_pending {
        return BatchWaitStep::WorkerEvent;
    }
    if expired {
        return BatchWaitStep::Expired;
    }
    BatchWaitStep::Idle
}

/// The Unix input wait's step bound: the sibling of [`BatchWaitStep`], used by
/// [`unix_input_wait_loop`] to size each `event::poll`.
///
/// Within the active frame cadence ([`ACTIVE_POLL_TIMEOUT`]) the step is 1 ms,
/// so the worker wake flag is re-checked on the same step the Windows console
/// wait uses and a queued delta/lifecycle event adds at most one step of
/// pickup latency on both platforms. Any longer (idle) wait returns its whole
/// remaining time instead: it stays ONE blocking `event::poll`, so the idle
/// wakeup budget (one loop wakeup per [`IDLE_POLL_TIMEOUT`]) is untouched.
#[doc(hidden)]
pub fn unix_wait_step(remaining: Duration) -> Duration {
    if remaining <= ACTIVE_POLL_TIMEOUT {
        remaining.min(Duration::from_millis(1))
    } else {
        remaining
    }
}

/// Wait up to `timeout` for a Windows console record without letting
/// crossterm's parser read it.
///
/// `event::poll` is the blocking wait everywhere else, but on Windows it reads
/// one `INPUT_RECORD` into crossterm's internal queue before returning. That
/// record never reaches `BatchReader`, and crossterm's surrogate pairing does
/// not distinguish key-down from key-up, so the first record after idle (a
/// high-surrogate press when typing a non-BMP emoji) used to die there. Polling
/// the console queue keeps the record on the batch path; `GetNumberOfConsoleInputEvents`
/// is a cheap non-blocking query and the 1 ms step preserves typing latency.
///
/// `wake` is the worker channel's "an event was queued" flag: the channel is
/// not a pollable handle, and without this check a provider delta (or a tool/
/// lifecycle event) that lands mid-wait is only picked up when the timeout
/// expires — measured p50 9.5 ms / p95 16.7 ms of added streaming latency, and
/// the same bound on the abort/tool-result repaint. The flag is checked on the
/// same 1 ms step as the console queue, so the pickup cost is one step.
#[cfg(windows)]
pub(crate) fn wait_for_win_batch_input(
    batch: &mut super::console_decode::win_batch_input::BatchReader,
    timeout: Duration,
    wake: &std::sync::atomic::AtomicBool,
) -> WinBatchWake {
    let deadline = Instant::now() + timeout;
    loop {
        let step = batch_wait_step(
            batch.pending(),
            wake.load(std::sync::atomic::Ordering::Acquire),
            Instant::now() >= deadline,
        );
        match step {
            BatchWaitStep::Ready => return WinBatchWake::Ready,
            BatchWaitStep::WorkerEvent => return WinBatchWake::WorkerEvent,
            BatchWaitStep::Expired => return WinBatchWake::Timeout,
            BatchWaitStep::Idle => {
                let remaining = deadline.saturating_duration_since(Instant::now());
                std::thread::sleep(remaining.min(Duration::from_millis(1)));
            }
        }
    }
}

/// The Unix input-wait decision loop, with the poll source injected so the
/// wait's schedule is unit-testable on every host (`tests/suites/
/// tui_input_wakeup.rs` drives it with a fake poll; the real wait passes
/// `event::poll`).
///
/// On Unix `event::poll` is the only input source and the worker channel is
/// not a pollable handle, so without the wake flag a delta/lifecycle event
/// that lands mid-wait is only picked up when the poll timeout expires (the
/// PIR-TUI-038 gap PIR-TUI-037 closed on Windows). The zero-timeout probe is
/// this wait's "input is queued" test — the Windows wait's `batch.pending()`
/// — and [`batch_wait_step`] keeps the same priority: ready input, then the
/// queued-worker-event wake, then the deadline, then one step of
/// [`unix_wait_step`].
#[doc(hidden)]
pub fn unix_input_wait_loop<F>(
    timeout: Duration,
    wake: &std::sync::atomic::AtomicBool,
    mut poll: F,
) -> std::io::Result<UnixWaitWake>
where
    F: FnMut(Duration) -> std::io::Result<bool>,
{
    let deadline = Instant::now() + timeout;
    loop {
        // The probe is also what moves the tty's available bytes into
        // crossterm's parser, so the step below can never spin on a partially
        // received escape sequence — and with `timeout` zero it still reads
        // input that is already waiting (the pre-fix `event::poll(ZERO)`
        // behavior).
        let input_pending = poll(Duration::ZERO)?;
        match batch_wait_step(
            usize::from(input_pending),
            wake.load(std::sync::atomic::Ordering::Acquire),
            Instant::now() >= deadline,
        ) {
            BatchWaitStep::Ready => return Ok(UnixWaitWake::Ready),
            // A queued worker event is a wake, never a sleep — including
            // at/after the deadline, where sleeping would strand it for
            // another poll timeout (the same priority the Windows wait pins).
            BatchWaitStep::WorkerEvent => return Ok(UnixWaitWake::WorkerEvent),
            BatchWaitStep::Expired => return Ok(UnixWaitWake::Timeout),
            BatchWaitStep::Idle => {
                let remaining = deadline.saturating_duration_since(Instant::now());
                if poll(unix_wait_step(remaining))? {
                    return Ok(UnixWaitWake::Ready);
                }
            }
        }
    }
}

/// Wait up to `timeout` for a crossterm input event while re-checking the
/// worker wake flag on every step — the Unix sibling of the Windows
/// `wait_for_win_batch_input`, on the same decision ([`batch_wait_step`]) and
/// with the same call-site contract (`Ready` reads input, `WorkerEvent`
/// re-enters the loop, `Timeout` falls through).
///
/// At the active frame cadence the flag is re-checked every millisecond (the
/// same step the Windows console wait uses, so the pickup cost is one step on
/// both platforms); an idle wait keeps its single long `event::poll`, so idle
/// wakeups are unchanged.
#[cfg(not(windows))]
pub(crate) fn wait_for_unix_input(
    timeout: Duration,
    wake: &std::sync::atomic::AtomicBool,
) -> std::io::Result<UnixWaitWake> {
    unix_input_wait_loop(timeout, wake, event::poll)
}
