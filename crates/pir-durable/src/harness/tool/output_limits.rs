use super::*;

// ─── Output limits and buffering ────────────────────────────────────────────

/// Which end of a stream a bounded window keeps.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Retain {
    /// Keep the first lines (the default).
    #[default]
    Head,
    /// Keep the last lines.
    Tail,
}

/// Retention limits of one output stream.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct OutputLimits {
    /// Maximum UTF-8 bytes kept.
    pub max_bytes: usize,
    /// Maximum lines kept.
    pub max_lines: usize,
    /// Which end is kept.
    pub retain: Retain,
}

impl Default for OutputLimits {
    fn default() -> Self {
        Self {
            max_bytes: DEFAULT_MAX_BYTES,
            max_lines: DEFAULT_MAX_LINES,
            retain: Retain::Head,
        }
    }
}

impl OutputLimits {
    /// Limits over the head of a stream.
    #[must_use]
    pub fn head(max_bytes: usize, max_lines: usize) -> Self {
        Self {
            max_bytes,
            max_lines,
            retain: Retain::Head,
        }
    }

    /// Limits over the tail of a stream.
    #[must_use]
    pub fn tail(max_bytes: usize, max_lines: usize) -> Self {
        Self {
            max_bytes,
            max_lines,
            retain: Retain::Tail,
        }
    }
}

/// Output a producer omitted before a chunk, measured on the decoded text.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct SkippedOutput {
    /// UTF-8 byte length of the omitted text.
    pub bytes: u64,
    /// Newlines (U+000A) in the omitted text.
    pub newlines: u64,
    /// Whether the omitted text ends with a newline.
    pub ends_with_newline: bool,
}

/// The window a tool's environment reports to, for its own output truncation.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct OutputWindow {
    /// Maximum UTF-8 bytes retained.
    pub max_bytes: usize,
    /// Maximum lines retained.
    pub max_lines: usize,
    /// Minimum pause between progress commits.
    pub min_interval_ms: u64,
    /// Bytes per second of a progress commit's own pause.
    pub bytes_per_second: u64,
}

/// Retained output and what the limits dropped.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct BoundedOutput {
    /// The retained text.
    pub text: String,
    /// UTF-8 bytes the whole stream lost.
    pub dropped_bytes: u64,
    /// Lines the whole stream lost.
    pub dropped_lines: u64,
}

/// An exact slice of a text within the limits, and what it left out.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct OutputSlice {
    /// The kept text.
    pub text: String,
    /// UTF-8 bytes kept.
    pub bytes: u64,
    /// UTF-8 bytes dropped.
    pub dropped_bytes: u64,
    /// Lines dropped.
    pub dropped_lines: u64,
}

/// Remove control characters that break display and transcripts; tabs and
/// newlines stay.
#[must_use]
pub fn sanitize_output(text: &str) -> String {
    text.chars()
        .filter(|ch| {
            let code = *ch as u32;
            !((code <= 0x08) || (0x0b..=0x1f).contains(&code) || (0xfff9..=0xfffb).contains(&code))
        })
        .collect()
}

/// The number of lines in `bytes`: newlines plus a final unterminated line.
pub(super) fn line_count(bytes: &[u8]) -> u64 {
    if bytes.is_empty() {
        return 0;
    }
    let newlines = bytes.iter().filter(|byte| **byte == b'\n').count() as u64;
    newlines + u64::from(bytes[bytes.len() - 1] != b'\n')
}

/// The last character boundary at or before `index`.
pub(super) fn character_end(bytes: &[u8], index: usize) -> usize {
    let mut end = index.min(bytes.len());
    while end > 0 && end < bytes.len() && (bytes[end] & 0xc0) == 0x80 {
        end -= 1;
    }
    end
}

/// The first character boundary at or after `index`.
pub(super) fn character_start(bytes: &[u8], index: usize) -> usize {
    let mut start = index.min(bytes.len());
    while start < bytes.len() && (bytes[start] & 0xc0) == 0x80 {
        start += 1;
    }
    start
}

/// Bound `text` to whole lines within the limits: the first lines for
/// [`Retain::Head`], the last for [`Retain::Tail`]. The result is an exact
/// slice, trailing newline included. A single line longer than `max_bytes` is
/// cut at the byte limit on a character boundary.
#[must_use]
pub fn bound_output(text: &str, limits: OutputLimits) -> OutputSlice {
    let bytes = text.as_bytes();
    let (from, to) = match limits.retain {
        Retain::Head => head_range(bytes, limits),
        Retain::Tail => tail_range(bytes, limits),
    };
    let kept = &bytes[from..to];
    OutputSlice {
        text: String::from_utf8_lossy(kept).into_owned(),
        bytes: kept.len() as u64,
        dropped_bytes: (bytes.len() - kept.len()) as u64,
        dropped_lines: line_count(bytes) - line_count(kept),
    }
}

pub(super) fn head_range(bytes: &[u8], limits: OutputLimits) -> (usize, usize) {
    if limits.max_lines == 0 || limits.max_bytes == 0 {
        return (0, 0);
    }
    let mut end = bytes.len();
    let mut lines = 0usize;
    for (index, byte) in bytes.iter().enumerate() {
        if *byte == b'\n' {
            lines += 1;
            if lines == limits.max_lines {
                end = index + 1;
                break;
            }
        }
    }
    if end > limits.max_bytes {
        let window = &bytes[..limits.max_bytes.min(bytes.len())];
        end = match window.iter().rposition(|byte| *byte == b'\n') {
            Some(newline) => newline + 1,
            None => character_end(bytes, limits.max_bytes),
        };
    }
    (0, end)
}

pub(super) fn tail_range(bytes: &[u8], limits: OutputLimits) -> (usize, usize) {
    if limits.max_lines == 0 || limits.max_bytes == 0 {
        return (bytes.len(), bytes.len());
    }
    // A trailing newline ends the last line rather than starting another.
    let last = if bytes.last() == Some(&b'\n') {
        bytes.len().checked_sub(2)
    } else {
        bytes.len().checked_sub(1)
    };
    let mut start = 0usize;
    let mut lines = 1usize;
    let mut index = last.and_then(|last| bytes[..=last].iter().rposition(|byte| *byte == b'\n'));
    while let Some(newline) = index {
        if lines == limits.max_lines {
            start = newline + 1;
            break;
        }
        lines += 1;
        index = if newline == 0 {
            None
        } else {
            bytes[..newline].iter().rposition(|byte| *byte == b'\n')
        };
    }
    if bytes.len() - start > limits.max_bytes {
        let from = bytes.len() - limits.max_bytes;
        let newline = bytes[from.saturating_sub(1)..]
            .iter()
            .position(|byte| *byte == b'\n')
            .map(|offset| from.saturating_sub(1) + offset);
        start = match newline {
            Some(newline) if newline + 1 < bytes.len() => newline + 1,
            _ => character_start(bytes, from),
        };
    }
    (start, bytes.len())
}

/// Bounded running output of one stream.
///
/// Accepting a chunk costs time proportional to the chunk: head retention stops
/// storing once the window is full, and tail retention drops stored text the
/// window no longer needs. Counts of the whole stream are kept so the dropped
/// totals stay exact.
#[derive(Clone, Debug)]
pub struct OutputBuffer {
    pub(super) limits: OutputLimits,
    pub(super) stored: String,
    pub(super) stored_newlines: u64,
    pub(super) full: bool,
    pub(super) total_bytes: u64,
    pub(super) total_newlines: u64,
    pub(super) ends_with_newline: bool,
}

impl OutputBuffer {
    /// A buffer with `limits`.
    #[must_use]
    pub fn new(limits: OutputLimits) -> Self {
        Self {
            limits,
            stored: String::new(),
            stored_newlines: 0,
            full: false,
            total_bytes: 0,
            total_newlines: 0,
            ends_with_newline: true,
        }
    }

    /// The limits this buffer keeps.
    #[must_use]
    pub fn limits(&self) -> OutputLimits {
        self.limits
    }

    /// Accept a chunk; returns whether anything was counted.
    ///
    /// `skipped` is output omitted right before the chunk; only tail retention
    /// accepts it, and it replaces whatever was stored.
    pub fn push(&mut self, chunk: &str, skipped: Option<SkippedOutput>) -> bool {
        if let Some(skipped) = skipped {
            debug_assert_eq!(
                self.limits.retain,
                Retain::Tail,
                "Skipped output requires tail retention"
            );
            if skipped.bytes > 0 {
                self.total_bytes = self.total_bytes.saturating_add(skipped.bytes);
                self.total_newlines = self.total_newlines.saturating_add(skipped.newlines);
                self.ends_with_newline = skipped.ends_with_newline;
                self.stored.clear();
                self.stored_newlines = 0;
            }
        }
        if chunk.is_empty() {
            return skipped.is_some();
        }
        self.total_bytes = self.total_bytes.saturating_add(chunk.len() as u64);
        let newlines = chunk.bytes().filter(|byte| *byte == b'\n').count() as u64;
        self.total_newlines = self.total_newlines.saturating_add(newlines);
        self.ends_with_newline = chunk.ends_with('\n');
        if self.full {
            return true;
        }
        self.stored.push_str(chunk);
        self.stored_newlines += newlines;
        match self.limits.retain {
            Retain::Head => {
                self.full = self.stored.len() > self.limits.max_bytes
                    || self.stored_newlines >= self.limits.max_lines as u64;
            }
            Retain::Tail => self.trim_tail(),
        }
        true
    }

    /// Drop stored text the tail window no longer needs, keeping a one-byte and
    /// one-line margin so a later window's first line can still be found.
    pub(super) fn trim_tail(&mut self) {
        loop {
            let over_bytes = self.stored.len() > self.limits.max_bytes + 1;
            let over_lines = self.stored_newlines > self.limits.max_lines as u64 + 1;
            if !over_bytes && !over_lines {
                return;
            }
            let mut drop = 0usize;
            if over_lines {
                if let Some(newline) = self.stored.find('\n') {
                    drop = newline + 1;
                }
            }
            if over_bytes {
                let mut at = self.stored.len() - (self.limits.max_bytes + 1);
                while at < self.stored.len() && !self.stored.is_char_boundary(at) {
                    at += 1;
                }
                drop = drop.max(at);
            }
            if drop == 0 || drop >= self.stored.len() {
                return;
            }
            self.stored.drain(..drop);
            self.stored_newlines = self.stored.bytes().filter(|byte| *byte == b'\n').count() as u64;
        }
    }

    /// Flush an incomplete trailing character; text is stored as a `String`, so
    /// there is never one to flush. The method exists for parity upstream.
    pub fn end(&mut self) {}

    /// Retained, sanitized output and what the limits dropped from the whole
    /// stream.
    #[must_use]
    pub fn snapshot(&self) -> BoundedOutput {
        let kept = bound_output(&self.stored, self.limits);
        let total_lines = self.total_newlines + u64::from(!self.ends_with_newline);
        let kept_lines = line_count(kept.text.as_bytes());
        BoundedOutput {
            text: sanitize_output(&kept.text),
            dropped_bytes: self.total_bytes.saturating_sub(kept.bytes),
            dropped_lines: total_lines.saturating_sub(kept_lines),
        }
    }
}

// ─── Progress pacing ────────────────────────────────────────────────────────

pub(super) type Waiter = tokio::sync::oneshot::Sender<Result<(), String>>;

/// Throttled progress commits: the first change after an idle period commits at
/// once; each commit then delays the next by at least `min_interval_ms` and by
/// its written size at [`PROGRESS_BYTES_PER_SECOND`]. At most one commit is in
/// flight; changes made meanwhile coalesce into the next one.
///
/// Port of chord's `Progress`. The pacing timer is a `tokio` sleep rather than
/// the harness clock's `setTimer`: the interval only paces display commits and
/// must never be durable work. `now` still reads the harness clock, so a test
/// clock controls whether a commit is due.
pub struct Progress {
    pub(super) inner: Arc<ProgressInner>,
}

/// How long [`Progress::stop`] waits for an in-flight commit to settle.
///
/// A commit runs in a DETACHED task. If that task is dropped at an await point
/// (runtime shutdown) or blocked forever inside the host write, nothing would
/// ever clear `in_flight`, and `stop().await` — which every tool call awaits
/// before it can settle — would wait forever. The deadline turns that hang into
/// an honest timeout the caller can report.
pub const PROGRESS_STOP_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(5);

pub(super) struct ProgressInner {
    pub(super) write: Arc<dyn Fn() -> BoxFuture<'static, Result<u64, String>> + Send + Sync>,
    pub(super) on_error: Arc<dyn Fn(String) + Send + Sync>,
    pub(super) min_interval_ms: u64,
    pub(super) now: Arc<dyn Fn() -> i64 + Send + Sync>,
    pub(super) stop_timeout: std::time::Duration,
    pub(super) state: Mutex<ProgressState>,
    pub(super) settled: tokio::sync::Notify,
}

#[derive(Default)]
pub(super) struct ProgressState {
    /// Waiters for the NEXT commit (they arrived after the current one began,
    /// or no commit is in flight).
    pub(super) waiters: Vec<Waiter>,
    /// Waiters of the commit currently in flight. Kept in the shared state, not
    /// moved into the spawned task, so a `stop()` timeout can settle them
    /// instead of leaving their `mark_and_wait` receivers hanging.
    pub(super) in_flight_waiters: Vec<Waiter>,
    pub(super) in_flight: bool,
    pub(super) pacing: bool,
    pub(super) next_at: i64,
    pub(super) dirty: bool,
    pub(super) stopped: bool,
}

/// What [`Progress::stop`] leaves for the caller to settle.
pub struct StopOutcome {
    /// Waiters the terminal commit must settle.
    pub(super) waiters: Vec<Waiter>,
    /// Whether an in-flight commit outlived the stop deadline. Its waiters were
    /// NOT part of a commit that ran, so the caller must settle them with an
    /// error instead of pretending the commit succeeded.
    pub(super) timed_out: bool,
}

impl StopOutcome {
    /// Whether the in-flight commit outlived the stop deadline.
    pub fn timed_out(&self) -> bool {
        self.timed_out
    }

    /// Take the waiters the caller must settle.
    pub fn into_waiters(self) -> Vec<Waiter> {
        self.waiters
    }
}

impl Progress {
    /// Build a progress pacer.
    pub fn new(
        write: Arc<dyn Fn() -> BoxFuture<'static, Result<u64, String>> + Send + Sync>,
        on_error: Arc<dyn Fn(String) + Send + Sync>,
        min_interval_ms: u64,
        now: Arc<dyn Fn() -> i64 + Send + Sync>,
    ) -> Self {
        Self {
            inner: Arc::new(ProgressInner {
                write,
                on_error,
                min_interval_ms,
                now,
                stop_timeout: PROGRESS_STOP_TIMEOUT,
                state: Mutex::new(ProgressState::default()),
                settled: tokio::sync::Notify::new(),
            }),
        }
    }

    /// Override how long [`Self::stop`] waits for an in-flight commit.
    ///
    /// The timeout lives in the shared inner state, which must still be unique,
    /// so this only has an effect on a freshly built `Progress` (its only use:
    /// tests that must not spend the production deadline).
    #[must_use]
    pub fn with_stop_timeout(mut self, timeout: std::time::Duration) -> Self {
        if let Some(inner) = Arc::get_mut(&mut self.inner) {
            inner.stop_timeout = timeout;
        }
        self
    }

    /// Schedule a commit.
    pub fn mark(&self) {
        {
            let mut state = self
                .inner
                .state
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            state.dirty = true;
        }
        self.schedule();
    }

    /// Schedule a commit; the receiver settles with the commit that includes
    /// this change.
    pub fn mark_and_wait(&self) -> tokio::sync::oneshot::Receiver<Result<(), String>> {
        let (sender, receiver) = tokio::sync::oneshot::channel();
        {
            let mut state = self
                .inner
                .state
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            state.waiters.push(sender);
            state.dirty = true;
        }
        self.schedule();
        receiver
    }

    /// Stop committing and wait, BOUNDED, for the commit in flight; returns the
    /// waiters the terminal commit must settle.
    ///
    /// The wait is bounded by [`PROGRESS_STOP_TIMEOUT`]: the commit runs in a
    /// detached task, and a task dropped at an await point or wedged inside the
    /// host write would otherwise make this wait — and therefore the tool call
    /// awaiting it — hang forever. A deadline hit is reported in the outcome so
    /// the caller can settle those waiters with an error instead of success.
    pub async fn stop(&self) -> StopOutcome {
        {
            let mut state = self
                .inner
                .state
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            state.stopped = true;
        }
        let deadline = tokio::time::Instant::now() + self.inner.stop_timeout;
        let timed_out = loop {
            let notified = self.inner.settled.notified();
            tokio::pin!(notified);
            // Enable before the flag is read: a settle between the read and the
            // await must not be lost.
            notified.as_mut().enable();
            let in_flight = self
                .inner
                .state
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .in_flight;
            if !in_flight {
                break false;
            }
            let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
            if tokio::time::timeout(remaining, notified).await.is_err() {
                // Re-check: the commit may have settled in the same tick the
                // deadline expired.
                let in_flight = self
                    .inner
                    .state
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .in_flight;
                break in_flight;
            }
        };
        let waiters = {
            let mut state = self
                .inner
                .state
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let mut waiters = std::mem::take(&mut state.waiters);
            if timed_out {
                // These belong to the commit that outlived the deadline. Settle
                // them here (the caller sends the error) rather than leaving a
                // `mark_and_wait` receiver hanging forever.
                waiters.extend(std::mem::take(&mut state.in_flight_waiters));
            }
            waiters
        };
        StopOutcome { waiters, timed_out }
    }

    pub(super) fn schedule(&self) {
        let mut state = self
            .inner
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if state.stopped || state.pacing || state.in_flight {
            return;
        }
        let wait = state.next_at - (self.inner.now)();
        if wait <= 0 {
            drop(state);
            self.flush();
            return;
        }
        state.pacing = true;
        drop(state);
        let inner = self.inner.clone();
        tokio::spawn(async move {
            tokio::time::sleep(std::time::Duration::from_millis(wait.max(0) as u64)).await;
            {
                let mut state = inner
                    .state
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                state.pacing = false;
            }
            // Re-checks the clock: a timer that fires early waits for the rest.
            Progress { inner }.schedule();
        });
    }

    pub(super) fn flush(&self) {
        {
            let mut state = self
                .inner
                .state
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if state.stopped || !state.dirty {
                return;
            }
            state.dirty = false;
            state.in_flight = true;
            // Ownership of the waiters stays in the shared state; the commit
            // task drains them under the lock when it finishes, and a
            // `stop()` timeout can drain them if it never does.
            state.in_flight_waiters = std::mem::take(&mut state.waiters);
        }
        let inner = self.inner.clone();
        tokio::spawn(async move {
            // `in_flight` is cleared by a DROP GUARD, not by the happy path
            // only: a task dropped at an await point (runtime shutdown) or one
            // unwinding out of a panicking `write` must still wake `stop()` and
            // settle its waiters with an error.
            let guard = FlushGuard {
                inner: inner.clone(),
            };
            let started = (inner.now)();
            let result = (inner.write)().await;
            let waiters = {
                let mut state = inner
                    .state
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                match &result {
                    Ok(bytes) => {
                        let paced = bytes.saturating_mul(1000) / PROGRESS_BYTES_PER_SECOND;
                        state.next_at = started + paced.max(inner.min_interval_ms) as i64;
                    }
                    Err(_) => {
                        state.next_at = started + inner.min_interval_ms as i64;
                    }
                }
                state.in_flight = false;
                std::mem::take(&mut state.in_flight_waiters)
            };
            let error = result.as_ref().err().cloned();
            let settled = result.clone().map(|_written| ());
            for waiter in waiters {
                let _ = waiter.send(settled.clone());
            }
            // OUTSIDE the state mutex: `on_error` is host code, and an
            // `on_error` that touches this `Progress` (`mark`/`stop`) would
            // self-deadlock on the std mutex if it ran while the lock was held.
            if let Some(error) = error {
                (inner.on_error)(error);
            }
            drop(guard);
            inner.settled.notify_waiters();
            Progress { inner }.schedule();
        });
    }
}

/// Settles an interrupted commit task: clears `in_flight`, settles its waiters
/// with an error and wakes [`Progress::stop`] on EVERY exit that does not reach
/// the task's normal completion — a panic inside the write or the future being
/// dropped (runtime shutdown).
///
/// The normal path clears `in_flight` itself before this guard runs, so the
/// guard is a no-op there.
struct FlushGuard {
    inner: Arc<ProgressInner>,
}

impl Drop for FlushGuard {
    fn drop(&mut self) {
        let abandoned = {
            let mut state = self
                .inner
                .state
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if state.in_flight {
                state.in_flight = false;
                Some(std::mem::take(&mut state.in_flight_waiters))
            } else {
                None
            }
        };
        if let Some(waiters) = abandoned {
            for waiter in waiters {
                let _ = waiter.send(Err(
                    "the progress commit was interrupted before it settled".to_owned()
                ));
            }
            self.inner.settled.notify_waiters();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::time::Duration;

    type WriteFn = Arc<dyn Fn() -> BoxFuture<'static, Result<u64, String>> + Send + Sync>;

    fn never_settles() -> WriteFn {
        Arc::new(|| {
            Box::pin(std::future::pending::<Result<u64, String>>())
                as BoxFuture<'static, Result<u64, String>>
        })
    }

    /// Pre-fix, `stop()` looped on `settled` with no deadline: a commit task
    /// that was dropped at an await point or wedged in the host write left
    /// `in_flight` set forever, and the tool call awaiting `stop()` hung with
    /// it. The deadline makes that an honest, reported timeout.
    #[tokio::test]
    async fn stop_gives_up_on_a_commit_that_never_settles() {
        let progress = Progress::new(
            never_settles(),
            Arc::new(|_message: String| {}),
            0,
            Arc::new(|| 0),
        )
        .with_stop_timeout(Duration::from_millis(50));
        let waiter = progress.mark_and_wait();
        let started = std::time::Instant::now();
        let stopped = progress.stop().await;
        assert!(
            started.elapsed() < Duration::from_secs(2),
            "stop() must be bounded, took {:?}",
            started.elapsed()
        );
        assert!(stopped.timed_out(), "a wedged commit is a timeout");
        let waiters = stopped.into_waiters();
        assert_eq!(waiters.len(), 1, "the queued waiter is handed back");
        for waiter in waiters {
            let _ = waiter.send(Err("did not settle".to_owned()));
        }
        assert!(
            waiter.await.expect("waiters settle").is_err(),
            "waiters are settled with an error, never a fake success"
        );
    }

    /// A commit task dropped at an await point (runtime shutdown) must clear
    /// `in_flight`; the drop guard is the only writer that guarantees it.
    #[test]
    fn a_cancelled_commit_task_clears_in_flight() {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("runtime");
        let mut receiver = None;
        let progress = runtime.block_on(async {
            let progress = Progress::new(
                never_settles(),
                Arc::new(|_message: String| {}),
                0,
                Arc::new(|| 0),
            )
            .with_stop_timeout(Duration::from_millis(50));
            let marked = progress.mark_and_wait();
            receiver = Some(marked);
            // Let the flush task start and park inside the write.
            tokio::task::yield_now().await;
            assert!(progress.inner.state.lock().unwrap().in_flight);
            progress
        });
        // Dropping the runtime drops the parked commit task -> FlushGuard::drop.
        drop(runtime);
        let mut receiver = receiver.expect("marked");
        assert!(
            matches!(&receiver.try_recv(), Ok(Err(message)) if message.contains("interrupted")),
            "an interrupted commit settles its waiter with an error, not a hang"
        );
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("runtime");
        let stopped = runtime.block_on(progress.stop());
        assert!(
            !stopped.timed_out(),
            "the cancellation guard cleared `in_flight`, so stop needs no timeout"
        );
    }

    /// `on_error` is host code. Running it under the state mutex made any
    /// `on_error` that touches this `Progress` (`mark`/`stop`) self-deadlock.
    #[tokio::test]
    async fn on_error_runs_with_the_state_lock_released() {
        let slot: Arc<Mutex<Option<Arc<ProgressInner>>>> = Arc::new(Mutex::new(None));
        let ran = Arc::new(AtomicBool::new(false));
        let observed_locked = Arc::new(AtomicBool::new(false));
        let slot_for_error = Arc::clone(&slot);
        let ran_for_error = Arc::clone(&ran);
        let locked_for_error = Arc::clone(&observed_locked);
        let on_error: Arc<dyn Fn(String) + Send + Sync> = Arc::new(move |_message: String| {
            ran_for_error.store(true, Ordering::SeqCst);
            let inner = slot_for_error
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .clone();
            if let Some(inner) = inner {
                // The exact lock `mark`/`stop`/`flush` take. `try_lock` (not
                // `lock`) keeps a regression a clean assertion failure instead
                // of a hung test.
                if let Ok(state) = inner.state.try_lock() {
                    drop(state);
                } else {
                    locked_for_error.store(true, Ordering::SeqCst);
                }
            }
        });
        let write: WriteFn = Arc::new(|| {
            Box::pin(async { Err("boom".to_owned()) }) as BoxFuture<'static, Result<u64, String>>
        });
        let progress = Progress::new(write, on_error, 0, Arc::new(|| 0))
            .with_stop_timeout(Duration::from_secs(2));
        *slot
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(Arc::clone(&progress.inner));
        progress.mark();
        let stopped = progress.stop().await;
        assert!(!stopped.timed_out(), "the failed commit settles at once");
        assert!(ran.load(Ordering::SeqCst), "on_error ran");
        assert!(
            !observed_locked.load(Ordering::SeqCst),
            "on_error ran while the state mutex was held"
        );
    }
}
