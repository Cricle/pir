use super::*;

/// Bounded slice used in the idle regime when the native wake semaphore is
/// unavailable: instead of the old 1 ms tick, the wait re-checks the worker
/// flag every 50 ms. Correctness is unchanged (the flag is the authority);
/// only the pickup latency for a worker event degrades, and only on a host
/// where `CreateSemaphoreW` failed.
#[doc(hidden)]
pub const FALLBACK_IDLE_SLICE: Duration = Duration::from_millis(50);

/// See [`BatchWaitStep`]. `console_pending` is the console input queue depth,
/// `worker_signaled` whether a worker event is queued, `expired` whether the
/// waiter's deadline has passed.
///
/// The Windows wait's decision (the platform-independent sibling of
/// [`unix_wait_step`]): ready input, then a queued worker event, then the
/// deadline, then one bounded step.
#[doc(hidden)]
pub fn win_wait_step(
    console_pending: usize,
    worker_signaled: bool,
    expired: bool,
) -> BatchWaitStep {
    if console_pending > 0 {
        return BatchWaitStep::Ready;
    }
    if worker_signaled {
        return BatchWaitStep::WorkerEvent;
    }
    if expired {
        return BatchWaitStep::Expired;
    }
    BatchWaitStep::Idle
}

/// [`win_wait_step`] under the historical name (the Unix wait shares it).
#[doc(hidden)]
pub fn batch_wait_step(
    console_pending: usize,
    worker_pending: bool,
    expired: bool,
) -> BatchWaitStep {
    win_wait_step(console_pending, worker_pending, expired)
}

/// How long one idle/active step of the Windows wait may block.
///
/// At the active frame cadence the flag is re-checked every 1 ms, matching
/// the previous typing-latency step. A longer (idle) wait with a native wake
/// handle blocks ONCE for its whole remaining time; without one it falls back
/// to [`FALLBACK_IDLE_SLICE`] slices (never the old 1 ms tick).
#[doc(hidden)]
pub fn win_wait_chunk(remaining: Duration, has_native_wake: bool) -> Duration {
    if remaining <= ACTIVE_POLL_TIMEOUT {
        remaining.min(Duration::from_millis(1))
    } else if has_native_wake {
        remaining
    } else {
        remaining.min(FALLBACK_IDLE_SLICE)
    }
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
/// `wake` is the worker channel's "an event was queued" signal: the channel is
/// not a pollable handle, and without this check a provider delta (or a tool/
/// lifecycle event) that lands mid-wait is only picked up when the timeout
/// expires — measured p50 9.5 ms / p95 16.7 ms of added streaming latency, and
/// the same bound on the abort/tool-result repaint.
///
/// At the active cadence the flag is checked every 1 ms (typing latency is
/// unchanged). An IDLE wait blocks once on
/// `WaitForMultipleObjects([console, wake semaphore], remaining)` instead of
/// spinning the flag for the whole idle timeout: the console signals when a
/// record is queued and the semaphore when a worker event is pushed. When the
/// semaphore could not be created the wait falls back to 50 ms bounded
/// slices.
#[cfg(windows)]
pub(crate) fn wait_for_win_batch_input(
    batch: &mut super::console_decode::win_batch_input::BatchReader,
    timeout: Duration,
    wake: &super::WorkerWake,
) -> WinBatchWake {
    use windows_sys::Win32::Foundation::{WAIT_OBJECT_0, WAIT_TIMEOUT};
    use windows_sys::Win32::System::Threading::WaitForMultipleObjects;

    let deadline = Instant::now() + timeout;
    loop {
        let step = win_wait_step(
            batch.pending(),
            wake.is_signaled(),
            Instant::now() >= deadline,
        );
        match step {
            BatchWaitStep::Ready => return WinBatchWake::Ready,
            BatchWaitStep::WorkerEvent => return WinBatchWake::WorkerEvent,
            BatchWaitStep::Expired => return WinBatchWake::Timeout,
            BatchWaitStep::Idle => {
                let remaining = deadline.saturating_duration_since(Instant::now());
                let Some(semaphore) = wake.raw_handle() else {
                    // No native wake handle: bounded slices, never the old
                    // 1 ms tick.
                    std::thread::sleep(win_wait_chunk(remaining, false));
                    continue;
                };
                // With the native semaphore, block ONCE on the console input
                // handle + the wake handle for the whole remaining time — in
                // the active regime too. `WaitForMultipleObjects` returns the
                // instant a key is queued, so the old 1 ms re-check slices
                // only bought ~1000 wakeups/s during a streaming turn (the
                // channel is not a pollable handle, but the semaphore is).
                let millis = u32::try_from(remaining.as_millis()).unwrap_or(u32::MAX);
                let handles = [batch.input_handle_raw(), semaphore];
                // SAFETY: both handles are live for the call (the batch
                // reader's shared console input handle and the wake
                // semaphore); a non-negative millisecond timeout bounds it.
                #[expect(
                    unsafe_code,
                    reason = "WaitForMultipleObjects bounds the input wait on the console + wake handles"
                )]
                let result = unsafe { WaitForMultipleObjects(2, handles.as_ptr(), 0, millis) };
                if result == WAIT_OBJECT_0 || result == WAIT_OBJECT_0 + 1 {
                    // Console input or a worker event: re-run the decision so
                    // readiness/flags stay the single authority.
                    continue;
                }
                if result == WAIT_TIMEOUT {
                    continue;
                }
                // WAIT_FAILED / abandoned: never spin; take one bounded slice
                // and let the flag check decide again.
                std::thread::sleep(FALLBACK_IDLE_SLICE);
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
