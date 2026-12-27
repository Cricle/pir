use super::*;

// ---------------------------------------------------------------------------
// The parent side: spawn the worker child, drive the protocol, fall back
// ---------------------------------------------------------------------------

/// Memoized `current_exe` support verdict: 1 = the hidden subcommand
/// answered the handshake, 2 = unavailable (fall straight to the thread
/// sandbox from now on); anything else = not probed yet.
///
/// All accesses use `Ordering::Relaxed` on purpose: this is a single
/// per-process memo of one probe verdict with no other state whose ordering
/// it could affect — the worst a stale read does is one redundant spawn
/// probe (or one redundant fallback), never a correctness issue.
pub(in crate::plugins::codemode) static WORKER_EXE_SUPPORT: AtomicU8 = AtomicU8::new(0);
pub(in crate::plugins::codemode) const EXE_OK: u8 = 1;
pub(in crate::plugins::codemode) const EXE_UNAVAILABLE: u8 = 2;

/// How long the parent waits for the `ready` handshake frame. A worker
/// answers immediately after parsing one line; anything slower is not a
/// codemode worker (a foreign `current_exe`, e.g. a test harness).
pub(in crate::plugins::codemode) const READY_TIMEOUT: Duration = Duration::from_secs(10);

/// After delivering an abort frame, how long the worker gets to report its
/// own `done` (the QuickJS interrupt handler stops the script) before the
/// parent kills it. Far shorter than the sandbox deadline.
pub(in crate::plugins::codemode) const ABORT_GRACE: Duration = Duration::from_secs(5);

/// Bounded fan-out: at most this many parent-side tool tasks may be in
/// flight at once. The bridge waits for each reply before the next call, so
/// a worker queuing more `Call` frames than this is misbehaving; the run is
/// torn down as a protocol error instead of spawning unbounded work.
pub(in crate::plugins::codemode) const MAX_IN_FLIGHT_TOOL_TASKS: usize = 32;

/// How long the parent waits for its own in-flight tool tasks to settle
/// after the protocol loop ends. They mostly await subprocesses, so a
/// cancelled task exits at its next await point; this bound is the last
/// resort before giving up (and warning) rather than hanging the outcome.
pub(in crate::plugins::codemode) const TOOL_TASK_DRAIN: Duration = Duration::from_secs(2);

/// `PIR_CODEMODE_WORKER` kill switch: `0` / `off` / `false` forces the
/// in-process thread sandbox.
pub(in crate::plugins::codemode) fn worker_mode_enabled() -> bool {
    !matches!(
        std::env::var("PIR_CODEMODE_WORKER").ok().as_deref(),
        Some("0") | Some("off") | Some("false")
    )
}

pub(in crate::plugins::codemode) fn mark_worker_unavailable(reason: &str) {
    WORKER_EXE_SUPPORT.store(EXE_UNAVAILABLE, Ordering::Relaxed);
    tracing::warn!(
        target: "codemode",
        "codemode worker process unavailable ({reason}); using the in-process thread sandbox"
    );
}

/// Consecutive transient worker failures (handshake timeout/EOF/read error or
/// a resource-exhaustion spawn failure). One bad run must not permanently
/// downgrade the process; three in a row do, so a genuinely broken exe does
/// not pay a spawn/handshake probe on every call.
pub(in crate::plugins::codemode) static WORKER_TRANSIENT_FAILURES: AtomicU8 = AtomicU8::new(0);

pub(in crate::plugins::codemode) fn note_worker_transient_failure(reason: &str) {
    let failures = WORKER_TRANSIENT_FAILURES.fetch_add(1, Ordering::Relaxed) + 1;
    if failures >= 3 {
        mark_worker_unavailable(reason);
        return;
    }
    tracing::warn!(
        target: "codemode",
        failures,
        "codemode worker failed transiently ({reason}); falling back to the in-process sandbox for this run"
    );
}

pub(in crate::plugins::codemode) fn reset_worker_transient_failures() {
    WORKER_TRANSIENT_FAILURES.store(0, Ordering::Relaxed);
}

pub(in crate::plugins::codemode) async fn write_request(
    stdin: &mut tokio::process::ChildStdin,
    frame: &WorkerRequest,
) -> std::io::Result<()> {
    let line = match checked_request_line(frame)? {
        Ok(line) => line,
        Err(bytes) => {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                frame_over_limit_message(bytes),
            ))
        }
    };
    write_request_line(stdin, &line).await
}

/// Write one already-serialized parent→worker frame line (flush included).
pub(in crate::plugins::codemode) async fn write_request_line(
    stdin: &mut tokio::process::ChildStdin,
    line: &str,
) -> std::io::Result<()> {
    stdin.write_all(line.as_bytes()).await?;
    stdin.flush().await
}

/// The serialized `result` reply for one bridge call, size-checked against
/// the frame definition: an over-cap reply (a tool result bigger than one
/// frame can carry) is replaced by a small explicit host-side error result,
/// so the script's call fails cleanly — the alternative would be the child's
/// over-cap verdict, which classified the whole run as a sandbox crash. The
/// replacement is small by construction (the cap always reserves the
/// envelope margin).
pub(in crate::plugins::codemode) fn checked_result_reply(
    id: u64,
    ok: bool,
    value: String,
    json: bool,
    error: Option<String>,
) -> std::io::Result<String> {
    let reply = WorkerRequest::Result {
        v: CODEMODE_WORKER_PROTOCOL_VERSION,
        id,
        ok,
        value,
        json,
        error,
    };
    match checked_request_line(&reply)? {
        Ok(line) => Ok(line),
        Err(bytes) => {
            let fallback = WorkerRequest::Result {
                v: CODEMODE_WORKER_PROTOCOL_VERSION,
                id,
                ok: false,
                value: String::new(),
                json: false,
                error: Some(frame_payload_limit_message("the tool result", bytes)),
            };
            match checked_request_line(&fallback)? {
                Ok(line) => Ok(line),
                Err(bytes) => Err(std::io::Error::new(
                    std::io::ErrorKind::InvalidData,
                    frame_over_limit_message(bytes),
                )),
            }
        }
    }
}

/// A persistent, cancel-safe line reader with a hard byte cap.
///
/// `tokio::io::Lines` buffers a line until its newline arrives, so a
/// foreign/tampered child could make the parent allocate an unbounded
/// half-line before the cap verdict ran. This adapter keeps the same
/// persistent-buffer cancel safety (`fill_buf` is cancel safe and no bytes are
/// consumed until a whole line/chunk is appended) but refuses the line as soon
/// as `cap + 1` bytes arrive, before the newline.
pub struct BoundedLines<R> {
    reader: R,
    buf: Vec<u8>,
    cap: usize,
}

impl<R> BoundedLines<R>
where
    R: tokio::io::AsyncBufRead + Unpin,
{
    pub fn new(reader: R, cap: usize) -> Self {
        Self {
            reader,
            buf: Vec::new(),
            cap,
        }
    }

    /// The next line (newline and optional CR stripped), or `None` at EOF.
    /// An over-cap line — with or without a terminating newline — is
    /// `InvalidData`; the buffer never grows past `cap`.
    pub async fn next_line(&mut self) -> std::io::Result<Option<String>> {
        loop {
            let available = self.reader.fill_buf().await?;
            if available.is_empty() {
                if self.buf.is_empty() {
                    return Ok(None);
                }
                if self.buf.len() + 1 > self.cap {
                    return Err(std::io::Error::new(
                        std::io::ErrorKind::InvalidData,
                        frame_size_limit_message(),
                    ));
                }
                let mut line = std::mem::take(&mut self.buf);
                if line.ends_with(b"\r") {
                    line.pop();
                }
                return String::from_utf8(line)
                    .map(Some)
                    .map_err(|error| std::io::Error::new(std::io::ErrorKind::InvalidData, error));
            }
            let newline = available.iter().position(|byte| *byte == b'\n');
            let take = newline.map_or(available.len(), |index| index + 1);
            if self.buf.len() + take > self.cap {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::InvalidData,
                    frame_size_limit_message(),
                ));
            }
            self.buf.extend_from_slice(&available[..take]);
            self.reader.consume(take);
            let Some(_) = newline else {
                continue;
            };
            let mut line = std::mem::take(&mut self.buf);
            line.pop();
            if line.ends_with(b"\r") {
                line.pop();
            }
            return String::from_utf8(line)
                .map(Some)
                .map_err(|error| std::io::Error::new(std::io::ErrorKind::InvalidData, error));
        }
    }
}

/// [`read_event_line`] over [`BoundedLines`]: production's parent-side reader.
/// The cap is enforced before the line completes, so a foreign child cannot
/// grow the half-line buffer between frames.
pub async fn read_event_line_bounded<R>(
    lines: &mut BoundedLines<R>,
) -> std::io::Result<Option<String>>
where
    R: tokio::io::AsyncBufRead + Unpin,
{
    loop {
        let line = match lines.next_line().await? {
            None => return Ok(None),
            Some(line) => line,
        };
        if is_node_watch_notification(&line) {
            continue;
        }
        return Ok(Some(line));
    }
}

/// Read ONE worker→parent frame line, capped by the effective frame-size
/// definition (`crate::plugins::codemode::frame_line_cap()`; [`MAX_FRAME_LINE_BYTES`] is its
/// default/no-override value): a completed line whose length (newline
/// included) exceeds the cap is a protocol-read failure (the caller tears
/// the run down as [`WorkerRunExit::Protocol`]).
///
/// Cancel-safe, unlike a raw `AsyncBufReadExt::read_line` (tokio documents
/// it as not cancel safe): the frame reader is the caller's PERSISTENT
/// [`tokio::io::Lines`] adapter, so a dropped read — the parent's `select!`
/// loop re-arms the future every iteration while the abort/deadline branches
/// can win — only parks the read. Bytes already received stay buffered in
/// the adapter, and the next call resumes the same half-line instead of
/// losing it (a lost half-line used to surface as a bogus "invalid event
/// frame" protocol failure after an abort poll or deadline fired mid-frame).
///
/// The cap verdict lands when the line completes: bytes are buffered until
/// then, and a line over the cap is an error, never a silent truncation
/// (the child's stdin reads keep the bounded `take` form). A well-behaved
/// child never produces an over-cap line: every writer on both sides refuses
/// an over-cap frame before writing it (see `write_event` /
/// `checked_result_reply` / `frame_line_cap`), so this read verdict is the
/// last-resort defense against a foreign/tampered peer.
///
/// This `Lines`-based form is kept for the public test seam; production's
/// parent loop uses [`read_event_line_bounded`], which refuses the half-line
/// before it grows past the cap.
pub async fn read_event_line<R>(lines: &mut tokio::io::Lines<R>) -> std::io::Result<Option<String>>
where
    R: tokio::io::AsyncBufRead + Unpin,
{
    loop {
        let line = match lines.next_line().await? {
            None => return Ok(None),
            // `next_line` strips the newline; the cap counts it, matching the
            // child's `take(cap + 1)` + `read_line` verdict (content + '\n' over
            // the cap is a failure, at the cap is fine).
            Some(line) if line.len() + 1 > crate::plugins::codemode::frame_line_cap() => {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::InvalidData,
                    frame_size_limit_message(),
                ))
            }
            Some(line) => line,
        };
        // Node 24/26 `--watch` leaks dependency reports onto the worker
        // channel (nodejs/node#65044); upstream `host.ts` drops them in its
        // message listener so they cannot fail the run as a broken bridge
        // (upstream #10725, `4130bd5b3`). The frame reader is the one choke
        // point for both the handshake and the event loop.
        if is_node_watch_notification(&line) {
            continue;
        }
        return Ok(Some(line));
    }
}

/// Whether a channel line is a Node `--watch` dependency report — an object
/// carrying `watch:import` or `watch:require` (Node 24/26 posts them on the
/// worker channel, nodejs/node#65044). Upstream's message listener ignores
/// exactly these (upstream `host.ts`, #10725). Public for tests/.
pub fn is_node_watch_notification(line: &str) -> bool {
    let Ok(value) = serde_json::from_str::<JsonValue>(line.trim()) else {
        return false;
    };
    let Some(fields) = value.as_object() else {
        return false;
    };
    fields.contains_key("watch:import") || fields.contains_key("watch:require")
}

/// Settle the in-flight tool-call tasks collected in `tasks` once the parent
/// protocol loop is over (called after the worker child has been killed).
///
/// With `graceful` (the worker reported its own `done`), the tasks are given
/// a bounded chance to finish on their own — every `Call` frame should
/// already have been answered before `done`, so the set is normally empty
/// and this is purely defensive. Without it (timeout / abort-grace expiry /
/// crash / protocol failure), every task is cancelled up front: the executor
/// awaits subprocesses, so cancellation ends each task at its next await
/// point. Tasks that do not stop within [`TOOL_TASK_DRAIN`] are aborted and
/// the wait is given up with a warning rather than blocking the outcome.
///
/// Public for the cancellation tests (`tests/codemode_worker_cancel.rs`).
pub async fn settle_tool_tasks(tasks: &ToolTaskSet, graceful: bool) {
    let mut handles = tasks
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .drain(..)
        .collect::<Vec<tokio::task::JoinHandle<()>>>();
    if handles.is_empty() {
        return;
    }
    let total = handles.len();
    let drain_deadline = tokio::time::Instant::now() + TOOL_TASK_DRAIN;
    if !graceful {
        for handle in &handles {
            handle.abort();
        }
    }
    while let Some(mut handle) = handles.pop() {
        let budget = drain_deadline.saturating_duration_since(tokio::time::Instant::now());
        // Joining through `&mut` keeps the handle owned, so a straggler that
        // outlives the drain budget can still be cancelled below. A task
        // that was already cancelled reports a `JoinError`, which settles
        // the join just like a clean finish.
        if tokio::time::timeout(budget, &mut handle).await.is_ok() {
            continue;
        }
        handle.abort();
        for handle in &handles {
            handle.abort();
        }
        tracing::warn!(
            target: "codemode",
            "timed out waiting for {total} in-flight codemode tool task(s) to settle; aborted the stragglers"
        );
        return;
    }
}

/// How the parent's protocol loop ended.
pub(in crate::plugins::codemode) enum WorkerRunExit {
    /// The worker's own `done` frame.
    Done {
        ok: bool,
        value: Option<String>,
        name: Option<String>,
        error: Option<String>,
        head: Option<String>,
    },
    /// The worker's `crash` frame (VM failure outside the script's control).
    Crash(String),
    /// The outer deadline fired; the child was killed.
    TimedOut(Duration),
    /// The worker did not stop within the abort grace period; killed.
    AbortGraceExpired,
    /// Protocol/IO failure after the handshake (no fallback: the script may
    /// already have executed tool calls).
    Protocol(String),
}
