use super::*;

// ---------------------------------------------------------------------------
// Sentinel scanning
// ---------------------------------------------------------------------------

/// Locate `RS rc ':' token RS` in the buffered stdout stream. Returns the
/// byte range `[start, end)` covering the sentinel plus the parsed rc. `None`
/// when absent — including when a possible partial sentinel still needs more
/// bytes (the scanner holds them back).
pub(in crate::coding_agent::tools) fn find_sentinel(
    buf: &[u8],
    token: &str,
) -> Option<(usize, usize, i64)> {
    let token_bytes = token.as_bytes();
    let mut from = 0;
    while let Some(rel) = buf[from..].iter().position(|&b| b == SENTINEL_RS) {
        let start = from + rel;
        let digits_start = start + 1;
        let mut i = digits_start;
        while i < buf.len() && buf[i].is_ascii_digit() && i - digits_start <= 10 {
            i += 1;
        }
        let digit_len = i - digits_start;
        if digit_len == 0 || digit_len > 10 {
            from = start + 1;
            continue;
        }
        let Some(&b':') = buf.get(i) else {
            // Either more digits are still in flight (≤10 kept back by the
            // tail buffer) or this is not a sentinel: wait for more bytes
            // when the colon could still arrive, otherwise skip.
            if digit_len == 10 || i < buf.len() {
                from = start + 1;
                continue;
            }
            return None;
        };
        i += 1;
        let token_end = i + token_bytes.len();
        match buf.get(token_end) {
            // Closing RS not arrived yet: hold and wait.
            None => return None,
            Some(&SENTINEL_RS) => {}
            Some(_) => {
                from = start + 1;
                continue;
            }
        }
        if &buf[i..token_end] != token_bytes {
            from = start + 1;
            continue;
        }
        let end = token_end + 1;
        let rc: i64 = std::str::from_utf8(&buf[digits_start..digits_start + digit_len])
            .ok()?
            .parse()
            .ok()?;
        return Some((start, end, rc));
    }
    None
}

pub(in crate::coding_agent::tools) fn append_to(sink: &Capture, chunk: &[u8]) {
    if chunk.is_empty() {
        return;
    }
    let mut guard = sink
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    guard.append(chunk);
}

pub(in crate::coding_agent::tools) type Capture = Arc<Mutex<ShellCapture>>;

pub(in crate::coding_agent::tools) enum Signal {
    Done(i64),
    Lost,
}

/// The in-flight command's stdout scanner: bytes before the sentinel feed the
/// capture when the stream is an output channel (see `capture_stdout`), the
/// sentinel is consumed, and later bytes follow the same rule. With a
/// per-invocation [`OutputChannel`] the bash member's stdout carries only the
/// sentinel, so non-sentinel bytes there are stragglers and are dropped.
pub(in crate::coding_agent::tools) struct ActiveScan {
    pub(in crate::coding_agent::tools) sink: Capture,
    pub(in crate::coding_agent::tools) token: String,
    /// Whether stdout bytes are command output. With a per-invocation
    /// [`OutputChannel`] the bash member's stdout is a pure control stream
    /// (only the sentinel belongs there), so everything else is a straggler
    /// from an earlier call and is dropped. Without a channel (file creation
    /// failed) stdout is the capture stream, exactly as before the channel.
    pub(in crate::coding_agent::tools) capture_stdout: bool,
    pub(in crate::coding_agent::tools) pending: Vec<u8>,
    pub(in crate::coding_agent::tools) rc: Option<i64>,
    pub(in crate::coding_agent::tools) done: Option<oneshot::Sender<Signal>>,
    /// Last stdout data arrival; drives the stale-tail flush (small outputs
    /// would otherwise never exceed the sentinel holdback window and stream
    /// nothing until the command completes).
    pub(in crate::coding_agent::tools) last_data: std::time::Instant,
}

impl ActiveScan {
    pub(in crate::coding_agent::tools) fn new(
        sink: Capture,
        token: String,
        capture_stdout: bool,
        done: oneshot::Sender<Signal>,
    ) -> Self {
        Self {
            sink,
            token,
            capture_stdout,
            pending: Vec::new(),
            rc: None,
            done: Some(done),
            last_data: std::time::Instant::now(),
        }
    }

    /// Append command output to the capture — unless this stream is the
    /// control channel only (see `capture_stdout`).
    pub(in crate::coding_agent::tools) fn emit(&self, bytes: &[u8]) {
        if self.capture_stdout {
            append_to(&self.sink, bytes);
        }
    }

    pub(in crate::coding_agent::tools) fn feed(&mut self, chunk: &[u8]) {
        self.last_data = std::time::Instant::now();
        if self.rc.is_some() {
            self.emit(chunk);
            return;
        }
        self.pending.extend_from_slice(chunk);
        match find_sentinel(&self.pending, &self.token) {
            Some((start, end, rc)) => {
                let pre: Vec<u8> = self.pending.drain(..start).collect();
                self.emit(&pre);
                self.pending.drain(..end - start);
                self.rc = Some(rc);
                // Straggler bytes after the sentinel belong to the command's
                // output stream (background writers), like upstream's pipe.
                let rest: Vec<u8> = std::mem::take(&mut self.pending);
                self.emit(&rest);
                if let Some(done) = self.done.take() {
                    let _ = done.send(Signal::Done(rc));
                }
            }
            None => {
                let keep = SENTINEL_MAX_LEN - 1;
                if self.pending.len() > keep {
                    let cut = self.pending.len() - keep;
                    let flush: Vec<u8> = self.pending.drain(..cut).collect();
                    self.emit(&flush);
                }
            }
        }
    }

    /// Flush held-back bytes that cannot be part of a sentinel when no new
    /// data has arrived for [`STALE_FLUSH_INTERVAL`]: without this, output
    /// smaller than the sentinel holdback window never streams mid-run.
    /// Bytes from the last `�` onward stay held (a partial sentinel may
    /// be forming there).
    pub(in crate::coding_agent::tools) fn flush_stale(&mut self, now: std::time::Instant) {
        if self.pending.is_empty() || self.rc.is_some() {
            return;
        }
        if now.duration_since(self.last_data) < STALE_FLUSH_INTERVAL {
            return;
        }
        let cut = self
            .pending
            .iter()
            .rposition(|&byte| byte == 0x1e)
            .unwrap_or(self.pending.len());
        if cut > 0 {
            let flushed: Vec<u8> = self.pending.drain(..cut).collect();
            self.emit(&flushed);
        }
    }

    pub(in crate::coding_agent::tools) fn flush_pending(&mut self) {
        if self.pending.is_empty() {
            return;
        }
        let flushed: Vec<u8> = std::mem::take(&mut self.pending);
        self.emit(&flushed);
    }
}

/// Routes pipe bytes for one member: the active command's scanner on stdout,
/// a straight capture append on stderr (the stderr stream never carries the
/// sentinel).
pub(in crate::coding_agent::tools) struct Gate {
    pub(in crate::coding_agent::tools) active: Mutex<Option<ActiveScan>>,
}

impl Gate {
    pub(in crate::coding_agent::tools) fn feed_stdout(&self, chunk: &[u8]) {
        let mut active = self
            .active
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(scan) = active.as_mut() {
            scan.feed(chunk);
        }
        // Between commands stdout has no call to attribute to (upstream would
        // have attached stragglers to the finished call's pipes); dropped.
    }

    /// Stale-tail flush for the active scanner (see
    /// [`ActiveScan::flush_stale`]); a no-op between commands.
    pub(in crate::coding_agent::tools) fn flush_stale(&self, now: std::time::Instant) {
        let mut active = self
            .active
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(scan) = active.as_mut() {
            scan.flush_stale(now);
        }
    }

    pub(in crate::coding_agent::tools) fn feed_stderr(&self, chunk: &[u8]) {
        let sink = {
            let active = self
                .active
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            active.as_ref().map(|scan| Arc::clone(&scan.sink))
        };
        if let Some(sink) = sink {
            append_to(&sink, chunk);
        }
    }

    pub(in crate::coding_agent::tools) fn on_stdout_eof(&self) {
        let mut active = self
            .active
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(scan) = active.as_mut() {
            if scan.rc.is_none() {
                scan.flush_pending();
                if let Some(done) = scan.done.take() {
                    let _ = done.send(Signal::Lost);
                }
            }
        }
    }

    pub(in crate::coding_agent::tools) fn flush_pending(&self) {
        let mut active = self
            .active
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(scan) = active.as_mut() {
            if scan.rc.is_none() {
                scan.flush_pending();
            }
        }
    }

    pub(in crate::coding_agent::tools) fn clear(&self) {
        *self
            .active
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = None;
    }
}
