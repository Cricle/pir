use super::*;

impl Terminal {
    fn detect_size() -> (usize, usize) {
        // Best-effort: crossterm size query without requiring a full event
        // loop.
        match crossterm::terminal::size() {
            Ok((cols, rows)) => (cols as usize, rows as usize),
            Err(_) => (80, 24),
        }
    }

    pub fn new() -> Self {
        Self::with_sink_factory(
            || Box::new(std::io::stdout()),
            crate::stdin_buffer::WriteLog::from_env(),
        )
    }

    /// [`Terminal::new`] with an injectable output-sink factory: `make_sink`
    /// is called twice, once for the async writer thread and once for the
    /// synchronous direct path. The output-writer tests use it to observe (or
    /// deliberately stall) the byte stream without touching process stdout.
    #[doc(hidden)]
    pub fn with_sink_factory(
        mut make_sink: impl FnMut() -> Box<dyn TerminalSink>,
        write_log: crate::stdin_buffer::WriteLog,
    ) -> Self {
        let (cols, rows) = Self::detect_size();
        let writer_state = Arc::new(OutputWriter::new(WRITER_QUEUE_CAPACITY));
        // A failed spawn leaves `writer` empty; the direct path still works
        // (and `write` falls back to it) instead of panicking at startup.
        let writer = if super::spawn_writer(make_sink(), Arc::clone(&writer_state)).is_ok() {
            Some(writer_state)
        } else {
            None
        };
        Self {
            columns: Mutex::new(cols),
            rows: Mutex::new(rows),
            writer,
            direct_out: Mutex::new(make_sink()),
            program_status: Mutex::new(ProgramStatusNegotiation::default()),
            write_log: std::sync::Arc::new(write_log),
        }
    }

    /// [`Terminal::new`] with an EXPLICIT write log (the `PI_TUI_WRITE_LOG`
    /// sink, injected). The render tests use it to observe the exact byte
    /// stream the terminal receives (first paint vs. forced repaint) without
    /// touching the process-global environment.
    pub fn with_write_log(log: crate::stdin_buffer::WriteLog) -> Self {
        Self::with_sink_factory(|| Box::new(std::io::stdout()), log)
    }

    pub fn columns(&self) -> usize {
        *self
            .columns
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    pub fn rows(&self) -> usize {
        *self
            .rows
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    /// Update the cached terminal geometry (P1-5: the event loop forwards
    /// `Event::Resize` here; the renderer reads the new size next frame and
    /// full-repaints on the width change).
    pub fn set_size(&self, cols: usize, rows: usize) {
        *self
            .columns
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = cols.max(1);
        *self
            .rows
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = rows.max(1);
    }

    /// Queue one output chunk for the dedicated writer thread.
    ///
    /// Never performs console I/O on the calling thread: the bytes are moved
    /// into the bounded queue and written by `pir-tui-writer` in order. When
    /// the queue is full the OLDEST pending frame is dropped, so the newest
    /// frame always wins and a stalled console cannot freeze the UI.
    /// `PI_TUI_WRITE_LOG` keeps its upstream semantics and is appended
    /// synchronously at call time, before the chunk is queued.
    pub fn write(&self, data: &str) {
        // Upstream `ProcessTerminal.write`: every chunk written to the
        // terminal is appended to `PI_TUI_WRITE_LOG` when that is configured.
        // Logged at call time so the transcript follows caller order (and
        // stays readable immediately after a render returns).
        self.write_log.append(data);
        match &self.writer {
            Some(writer) => writer.enqueue(data.as_bytes().to_vec()),
            // Writer thread unavailable (spawn failure): keep the pre-W10-I
            // behavior rather than dropping output.
            None => self.write_direct(data),
        }
    }

    /// [`Terminal::write`] taking the already-built output buffer by value:
    /// `String::into_bytes` hands the renderer's frame allocation to the
    /// writer thread instead of copying the whole frame into a fresh `Vec`
    /// every repaint. The render path builds one `String` per frame, so this
    /// removes a full-frame allocation + memcpy from the hot path.
    #[doc(hidden)]
    pub fn write_owned(&self, data: String) {
        self.write_log.append(&data);
        match &self.writer {
            Some(writer) => writer.enqueue(data.into_bytes()),
            None => self.write_direct(&data),
        }
    }

    /// Detached sink for text that must ride the SAME writer queue as frames
    /// (OSC 52 clipboard writes): enqueues through `OutputWriter`, appends to
    /// `PI_TUI_WRITE_LOG`, and participates in the queue's drop accounting.
    /// `None` when the writer thread is unavailable; the caller then falls
    /// back to its own stdout path.
    pub(crate) fn clipboard_sink(
        &self,
    ) -> Option<std::sync::Arc<dyn Fn(String) + Send + Sync>> {
        let writer = self.writer.clone()?;
        let log = std::sync::Arc::clone(&self.write_log);
        Some(std::sync::Arc::new(move |data: String| {
            log.append(&data);
            writer.enqueue(data.into_bytes());
        }))
    }

    /// Synchronous direct-write path: write + flush on the calling thread,
    /// bypassing the frame queue. Setup/teardown sequences (alternate screen,
    /// raw-mode restore, the final cursor placement) use this so a congested
    /// queue can never swallow or delay the terminal restore. Logged exactly
    /// like [`Terminal::write`].
    pub fn write_sync(&self, data: &str) {
        self.write_log.append(data);
        self.write_direct(data);
    }

    fn write_direct(&self, data: &str) {
        use std::io::Write;
        let mut out = self
            .direct_out
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let _ = out.write_all(data.as_bytes());
        let _ = out.flush();
    }

    /// Wait at most `timeout` for every frame enqueued before this call to be
    /// written (or dropped by the coalescing rule). Returns `true` when the
    /// queue drained within the bound — never blocks indefinitely. Used at
    /// startup/cleanup/exit so the final frame is on screen before teardown.
    pub fn flush_bounded(&self, timeout: Duration) -> bool {
        match &self.writer {
            Some(writer) => writer.flush_bounded(timeout),
            None => true,
        }
    }

    /// Tell the async writer to drain what is queued and exit (idempotent).
    /// Teardown routes through this after [`TuiCore::stop`]'s final direct
    /// write so no queued frame can outlive the terminal restore; `Terminal`'s
    /// `Drop` is the fallback for every other exit path.
    pub fn close_writer(&self) {
        if let Some(writer) = &self.writer {
            writer.close();
        }
    }

    /// The frame writer, for a teardown path that must drain it BEFORE
    /// releasing the surface ([`TerminalRestoreGuard`]'s drop). `None` only when
    /// the writer thread could not be spawned; the direct-write path is used
    /// then and nothing is queued.
    pub(crate) fn frame_writer(&self) -> Option<std::sync::Arc<crate::core::OutputWriter>> {
        self.writer.clone()
    }

    /// Frames dropped by the oldest-first coalescing rule (diagnostics/tests).
    #[doc(hidden)]
    pub fn dropped_frames(&self) -> u64 {
        self.writer
            .as_ref()
            .map(|writer| writer.dropped_frames())
            .unwrap_or(0)
    }

    /// Count of QUEUED frames dropped so far. Unlike [`Self::dropped_frames`]
    /// this is lock-free: the renderer reads it once per frame to detect that
    /// its in-memory diff baseline no longer matches the screen and the next
    /// frame must be a full repaint.
    #[doc(hidden)]
    pub fn drop_epoch(&self) -> u64 {
        self.writer
            .as_ref()
            .map(|writer| writer.drop_epoch.load(Ordering::Relaxed))
            .unwrap_or(0)
    }

    /// Frames still waiting for the writer thread (diagnostics/tests).
    #[doc(hidden)]
    pub fn pending_frames(&self) -> usize {
        self.writer
            .as_ref()
            .map(|writer| writer.pending_frames())
            .unwrap_or(0)
    }

    /// Monotonically increasing count of chunks enqueued so far (the write
    /// sequence; diagnostics/tests).
    #[doc(hidden)]
    pub fn write_sequence(&self) -> u64 {
        self.writer
            .as_ref()
            .map(|writer| writer.enqueued_seq())
            .unwrap_or(0)
    }

    /// Terminal title (upstream `terminal.setTitle` → OSC 0).
    pub fn set_title(&self, title: &str) {
        self.write(&format!("\x1b]0;{title}\x07"));
    }

    // -----------------------------------------------------------------------
    // OSC 7501 program status (upstream ProcessTerminal's setProgramStatus /
    // writeProgramStatus / stop-clear path).
    // -----------------------------------------------------------------------

    fn program_status_state(&self) -> std::sync::MutexGuard<'_, ProgramStatusNegotiation> {
        self.program_status
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    /// Send the OSC 7501 support query once per connection (upstream
    /// `queryAndEnableKittyProtocol`'s program-status half). `PI_PROGRAM_STATUS=1`
    /// always reports, `0` never reports; otherwise the report is sent only
    /// after the terminal answers the query
    /// (see [`Terminal::handle_program_status_reply`]).
    ///
    /// pir deviation: the support query itself is deliberately NOT written to
    /// the terminal. crossterm owns stdin parsing and would mangle the
    /// terminal's reply into key events, so support can never be confirmed
    /// in-process; `query_pending` is cleared by the event loop's grace
    /// timeout instead (upstream clears it on the DA1 answer). Reports
    /// therefore flow only with `PI_PROGRAM_STATUS=1` unless a future
    /// raw-stdin path re-enables the probe by writing
    /// [`crate::program_status::PROGRAM_STATUS_QUERY`] and feeding
    /// [`Terminal::handle_program_status_reply`].
    pub fn begin_program_status_negotiation(&self) {
        let mut state = self.program_status_state();
        if state.negotiation_started {
            return;
        }
        let query = state.begin();
        let resend = if state.supported {
            state.latest.as_ref().map(format_program_status)
        } else {
            None
        };
        drop(state);
        // The query is computed by `begin()` (state machine parity with
        // upstream) but intentionally not written — see the doc comment.
        let _ = query;
        if let Some(resend) = resend {
            self.write(&resend);
        }
    }

    /// Feed a raw input sequence into the negotiation: returns `true` when the
    /// sequence is the OSC 7501 support reply, in which case support is
    /// confirmed and the latest status is re-sent (upstream stdin branch on
    /// `isProgramStatusReply`).
    pub fn handle_program_status_reply(&self, sequence: &str) -> bool {
        if !is_program_status_reply(sequence) {
            return false;
        }
        let mut state = self.program_status_state();
        if state.query_pending {
            state.query_pending = false;
            state.supported = true;
            let resend = state.latest.as_ref().map(format_program_status);
            drop(state);
            if let Some(resend) = resend {
                self.write(&resend);
            }
        }
        true
    }

    /// The last owed DA1 answer arrived without a preceding OSC 7501 reply: the
    /// terminal does not support program status (upstream clears
    /// `programStatusQueryPending` when `pendingKeyboardProtocolDeviceAttributes`
    /// reaches 0).
    pub fn program_status_query_timeout(&self) {
        self.program_status_state().query_pending = false;
    }

    /// Report what the program is doing (OSC 7501). Sent only to terminals
    /// that support it (confirmed reply or `PI_PROGRAM_STATUS=1`); the latest
    /// status is re-sent when support is confirmed or the terminal restarts
    /// (upstream `setProgramStatus`).
    pub fn set_program_status(&self, status: &ProgramStatus) {
        let mut state = self.program_status_state();
        if !state.negotiation_started {
            // Upstream negotiates during start(); pir's start path lives
            // outside this module, so the first report lazily starts it. The
            // support query itself is not written — see
            // [`Terminal::begin_program_status_negotiation`].
            let query = state.begin();
            let _ = query;
            drop(state);
            state = self.program_status_state();
        }
        state.latest = if status.state == ProgramStatusState::Clear {
            None
        } else {
            Some(status.clone())
        };
        if !state.supported {
            return;
        }
        let encoded = format_program_status(status);
        drop(state);
        self.write(&encoded);
    }

    /// Remove the status while stopped, for example after exit or while
    /// suspended; a restart negotiates and reports again (upstream `stop()`).
    /// The latest status is kept so it can be re-sent.
    pub fn stop_program_status(&self) {
        let mut state = self.program_status_state();
        let clear = if state.supported && state.latest.is_some() {
            Some(format_program_status(&ProgramStatus::new(
                ProgramStatusState::Clear,
            )))
        } else {
            None
        };
        state.supported = false;
        state.query_pending = false;
        drop(state);
        if let Some(clear) = clear {
            // Teardown-adjacent control sequence: direct path, so a busy
            // frame queue cannot delay it.
            self.write_sync(&clear);
        }
    }

    /// Expose the negotiated state for tests and future stdin wiring.
    pub fn program_status_negotiation(
        &self,
    ) -> std::sync::MutexGuard<'_, ProgramStatusNegotiation> {
        self.program_status_state()
    }
}

impl Default for Terminal {
    fn default() -> Self {
        Self::new()
    }
}

impl Drop for Terminal {
    fn drop(&mut self) {
        // Let the writer drain what is already queued and exit. Never block
        // the dropper: a stalled sink only keeps the detached thread alive.
        if let Some(writer) = &self.writer {
            writer.close();
        }
    }
}
