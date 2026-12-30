use super::*;

/// Write the exit transcript dump (`fullscreenExitOutput=transcript`):
/// a leading `\r`, the rows joined by `\r\n`, then a trailing `\r\n`.
///
/// PIR-TUI-040: the row slice is written STREAMED through a bounded scratch
/// buffer instead of one `String` holding the whole dump, so a large
/// materialized band (tens of thousands of rows on a big session) does not pay
/// a second copy of every row plus a message-sized buffer at exit. The byte
/// stream — and therefore the screen the shell leaves behind — is identical;
/// only the number of `write_all` calls and the peak allocation change.
/// `#[doc(hidden)]` seam: the tests pin the exact bytes.
#[doc(hidden)]
pub fn write_transcript_dump(out: &mut dyn Write, lines: &[String]) -> std::io::Result<()> {
    if lines.is_empty() {
        return Ok(());
    }
    let mut buffer = String::with_capacity(TRANSCRIPT_DUMP_CHUNK_BYTES + 2);
    buffer.push('\r');
    for (index, line) in lines.iter().enumerate() {
        if index > 0 {
            buffer.push_str("\r\n");
        }
        buffer.push_str(line);
        if buffer.len() >= TRANSCRIPT_DUMP_CHUNK_BYTES {
            out.write_all(buffer.as_bytes())?;
            buffer.clear();
        }
    }
    buffer.push_str("\r\n");
    out.write_all(buffer.as_bytes())
}

/// The signal number a handler recorded, or `0` when none arrived.
#[cfg(unix)]
fn termination_signal() -> i32 {
    TERMINATION_SIGNAL.load(Ordering::SeqCst)
}

/// Reset the latch. Called when the TUI takes the surface, so a signal that
/// arrived while a previous mode ran cannot end this one.
#[cfg(unix)]
pub(crate) fn clear_termination_signal() {
    TERMINATION_SIGNAL.store(0, Ordering::SeqCst);
}

#[cfg(not(unix))]
pub(crate) fn clear_termination_signal() {}

/// Install SIGTERM/SIGHUP/SIGINT handlers that record the signal and return
/// control to the event loop.
///
/// A no-op on a non-Unix host: Windows delivers no POSIX signals, and the
/// console-close/ctrl-break path lives in the print host's handler.
#[cfg(unix)]
pub(crate) fn install_termination_signal_handlers() {
    extern "C" fn record(signal: libc::c_int) {
        // Async-signal-safe by construction: a relaxed atomic store.
        TERMINATION_SIGNAL.store(i32::from(signal as i16), Ordering::SeqCst);
    }
    // L10: save the previous dispositions so `restore_termination_signal_
    // handlers` can put them back. A host that installed its own SIGINT
    // handler (an embedding process, a test harness) must get it back after
    // the TUI exits; leaving ours installed swallowed its Ctrl-C forever.
    let mut saved = PREVIOUS_SIGNAL_ACTIONS
        .lock()
        .unwrap_or_else(|poison| poison.into_inner());
    for signal in [libc::SIGTERM, libc::SIGHUP, libc::SIGINT] {
        // SAFETY: `sigaction` with a handler that only stores into a static
        // atomic. `sa_sigaction` is not set (`SA_SIGINFO` off), the mask is
        // empty, and flags stay 0 — a plain handler with no alternate stack.
        #[expect(
            unsafe_code,
            reason = "sigaction installs the async-signal-safe termination latch"
        )]
        unsafe {
            let mut action: libc::sigaction = std::mem::zeroed();
            action.sa_sigaction = record as *const () as usize;
            libc::sigemptyset(&mut action.sa_mask);
            action.sa_flags = 0;
            let mut previous: libc::sigaction = std::mem::zeroed();
            if libc::sigaction(signal, &action, &mut previous) == 0 {
                saved.push((signal, previous));
            }
        }
    }
}

/// L10: restore the signal dispositions [`install_termination_signal_handlers`]
/// replaced. Idempotent; a no-op where nothing was saved (non-Unix, or the
/// install never ran).
#[cfg(unix)]
pub fn restore_termination_signal_handlers() {
    let mut saved = PREVIOUS_SIGNAL_ACTIONS
        .lock()
        .unwrap_or_else(|poison| poison.into_inner());
    for (signal, action) in saved.drain(..) {
        // SAFETY: restoring a `sigaction` this process captured moments ago.
        #[expect(
            unsafe_code,
            reason = "sigaction restores the previous termination disposition"
        )]
        unsafe {
            libc::sigaction(signal, &action, std::ptr::null_mut());
        }
    }
}

#[cfg(not(unix))]
pub fn restore_termination_signal_handlers() {}

#[cfg(not(unix))]
pub(crate) fn install_termination_signal_handlers() {}

/// Whether the loop must exit because a termination signal arrived.
pub(crate) fn termination_requested() -> bool {
    #[cfg(unix)]
    {
        termination_signal() != 0
    }
    #[cfg(not(unix))]
    {
        false
    }
}

/// The exit code a termination signal maps to (128 + signal), or `None`.
///
/// Matches the print host's convention (SIGTERM→143, SIGHUP→129, SIGINT→130);
/// applied only when the normal TUI teardown finished.
pub fn termination_exit_code() -> Option<i32> {
    #[cfg(unix)]
    {
        let signal = termination_signal();
        (signal != 0).then_some(128 + signal)
    }
    #[cfg(not(unix))]
    {
        None
    }
}

/// Explicit ANSI disables for the pointer-reporting and focus-reporting modes
/// the outer terminal may still hold, written LAST on every teardown path
/// (normal quit and panic/early restore).
///
/// `DisableMouseCapture` only restores the Windows CONSOLE input mode; conhost
/// translates that into its own `ESC[?1003;1006l` and can emit
/// `ESC[?1003;1006h` again when the console mode changes later in teardown
/// (measured on the 120x40 ConPTY: the final capture carried two enables and
/// one disable, leaving the host terminal in mouse-reporting mode after the
/// process exited). The focus-reporting mode is not managed by crossterm at
/// all, but the console session prologue enables it (`ESC[?1004h` observed as
/// the first bytes a ConPTY child receives), so it is disarmed explicitly too.
/// These are the sequences the OUTER terminal honors, and they are idempotent.
pub fn reset_pointer_modes(out: &mut dyn Write) -> std::io::Result<()> {
    out.write_all(b"\x1b[?1000l\x1b[?1002l\x1b[?1003l\x1b[?1006l\x1b[?1004l")?;
    out.flush()
}

/// Restore terminal state after a panic unwind too. `DisableMouseCapture`
/// balances the fullscreen startup `EnableMouseCapture` — and is a harmless
/// no-op in regular mode, which never captures the mouse (see the startup
/// call). Crossterm's disable sequence also switches the terminal back to
/// normal-screen reporting; enabling and disabling are idempotent on every
/// terminal that supports either.
pub fn cleanup_terminal() -> std::io::Result<()> {
    use crossterm::cursor::Show;
    TUI_OWNS_TERMINAL.with(|owns| owns.set(false));
    // L10: give the host back the signal dispositions the TUI replaced.
    restore_termination_signal_handlers();
    // Balance the startup `enable_windows_vt_input`, which the default startup
    // path no longer installs (it runs only behind the `PIR_TUI_VT_INPUT`
    // opt-in). With the opt-in off this is a pure no-op: `stdin_buffer`'s
    // captured previous mode starts unset, so the restore returns without
    // touching the console. When the opt-in did run it restores the console's
    // previous input mode (upstream leaves the console-global flag set; pir
    // restores it so it cannot leak into the parent shell). FIX-B05:
    // `App::new` also clears the console's QuickEdit flag (a mouse selection
    // otherwise suspends output and looks like a dead TUI); the shared
    // teardown restores it on every cleanup path. Non-Windows is a no-op.
    let raw = teardown_terminal_modes(&mut RealTerminalModeOps);
    let mut out = std::io::stdout();
    let screen = out.execute(LeaveAlternateScreen).map(|_| ());
    // A panic/early exit must not leave the previous frame on either screen.
    let _ = out.execute(Clear(ClearType::All));
    let _ = out.execute(MoveTo(0, 0));
    let _ = out.execute(Show);
    let _ = out.execute(DisableBracketedPaste);
    let _ = out.execute(DisableMouseCapture);
    // After `DisableMouseCapture` (which restores the startup mode and so
    // re-sets ENABLE_MOUSE_INPUT on ConPTY — measured 0x01f7), clear the bit
    // again, then write the explicit pointer/focus disables last.
    let _ = crate::stdin_buffer::disable_windows_mouse_input();
    let _ = reset_pointer_modes(&mut out);
    raw.and(screen)
}

impl TerminalRestoreGuard {
    pub(crate) fn new() -> Self {
        Self {
            armed: std::cell::Cell::new(true),
            writer: None,
        }
    }

    /// Adopt the frame writer so [`Drop`] can drain it before restoring the
    /// surface (see the type docs for why the order matters).
    pub(crate) fn track_writer(
        &mut self,
        writer: Option<std::sync::Arc<crate::core::OutputWriter>>,
    ) {
        self.writer = writer;
    }

    pub(crate) fn disarm(&self) {
        self.armed.set(false);
        TUI_OWNS_TERMINAL.with(|owns| owns.set(false));
    }

    /// Disarm without clearing the process-wide ownership flag. The startup
    /// guard uses this when the post-`App::new` guard takes over restoration:
    /// the successor is still armed and must see `TUI_OWNS_TERMINAL = true`.
    pub(crate) fn disarm_keeping_ownership(&self) {
        self.armed.set(false);
    }
}

impl Drop for TerminalRestoreGuard {
    fn drop(&mut self) {
        // FIX-B04: `cleanup_terminal` clears `TUI_OWNS_TERMINAL` on entry. The
        // panic hook runs it BEFORE printing the panic message, so the guard
        // left armed by the unwind must skip a second cleanup — its
        // `Clear(All)` would erase the panic text.
        if restore_guard_should_cleanup(self.armed.get()) {
            // Put the queued frames on the CURRENT screen before leaving it.
            // `close` lets the writer thread finish what is already queued and
            // exit; `flush_bounded` gives it a bounded window to do so. The
            // queue is bounded and teardown is not latency-sensitive, so this
            // cannot park the dropper past the timeout.
            if let Some(writer) = &self.writer {
                drain_writer_before_restore(writer);
            }
            let _ = cleanup_terminal();
        }
    }
}

/// Whether [`TerminalRestoreGuard::drop`] may restore the terminal: the guard
/// is still armed AND this thread still owns the live TUI surface.
fn restore_guard_should_cleanup(armed: bool) -> bool {
    restore_guard_decision(armed, TUI_OWNS_TERMINAL.with(|owns| owns.get()))
}

fn restore_guard_decision(armed: bool, owns: bool) -> bool {
    armed && owns
}

/// Test seam for [`restore_guard_decision`] (FIX-B04): the guard table
/// without touching the process terminal. `owns == false` is the state the
/// panic hook leaves behind before it prints the panic text.
#[doc(hidden)]
pub fn restore_guard_should_cleanup_for_test(armed: bool, owns: bool) -> bool {
    restore_guard_decision(armed, owns)
}

/// Drain the frame queue before the surface is handed back.
///
/// This is the guard's drop body minus `cleanup_terminal`: `close` lets the
/// writer thread finish what is queued and exit, `flush_bounded` gives it a
/// bounded window. Returns whether the queue settled inside the bound.
///
/// Split out so the ORDER is testable against a gated sink: the caller can
/// assert the queued bytes reached the sink before it emits the restore
/// sequence. Calling this twice is harmless (a closed writer still drains).
fn drain_writer_before_restore(writer: &crate::core::OutputWriter) -> bool {
    writer.close();
    writer.flush_bounded(crate::core::STOP_FLUSH_TIMEOUT)
}

/// [`drain_writer_before_restore`] for tests, through the public `Terminal`
/// surface (the frame writer itself is crate-private).
#[doc(hidden)]
pub fn drain_writer_before_restore_for_test(terminal: &crate::core::Terminal) -> bool {
    match terminal.frame_writer() {
        Some(writer) => drain_writer_before_restore(&writer),
        None => true,
    }
}

thread_local! {
    /// True only on the thread that owns the live TUI surface (set by
    /// [`run`], cleared by [`cleanup_terminal`]). A panic on any other thread
    /// — the renderer/terminal-input worker pools, provider tasks — must not
    /// touch the terminal: the old hook restored the alt screen from those
    /// threads too, tearing down a healthy UI on a contained worker panic.
    static TUI_OWNS_TERMINAL: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
    /// Depth of [`catch_contained`] scopes on this thread. A panic inside one
    /// is contained by its caller and will not unwind the event loop, so the
    /// panic hook must not restore/clear the still-live TUI surface for it.
    static CONTAINED_PANIC_DEPTH: std::cell::Cell<u32> = const { std::cell::Cell::new(0) };
}

/// Mark the current thread as owning the TUI surface (see
/// [`TUI_OWNS_TERMINAL`]). Called by [`run`] on the UI thread.
pub(crate) fn mark_tui_thread_owns_terminal() {
    TUI_OWNS_TERMINAL.with(|owns| owns.set(true));
}

impl ContainedPanicScope {
    pub(crate) fn new() -> Self {
        CONTAINED_PANIC_DEPTH.with(|depth| depth.set(depth.get().saturating_add(1)));
        Self
    }
}

impl Drop for ContainedPanicScope {
    fn drop(&mut self) {
        CONTAINED_PANIC_DEPTH.with(|depth| depth.set(depth.get().saturating_sub(1)));
    }
}

/// `catch_unwind` for code the TUI deliberately contains (a panicking
/// component, provider or dispatcher must not take down the event loop). The
/// panic hook sees [`ContainedPanicScope`] and skips the terminal restore.
pub(crate) fn catch_contained<T>(f: impl FnOnce() -> T) -> std::thread::Result<T> {
    let _scope = ContainedPanicScope::new();
    std::panic::catch_unwind(std::panic::AssertUnwindSafe(f))
}

/// P2-6: restore raw mode + the alternate screen before the panic message
/// prints, so a panic that escapes the event loop leaves a usable terminal.
/// The crash is also persisted to `<agentDir>/crashes.json` (upstream
/// `core/crash-log.ts`) before the previous hook runs; `record_panic` dedupes
/// per thread, so the process-level hook `main` installs records the same
/// panic once.
///
/// Only the UI thread that owns the surface restores it: a contained panic (a
/// `catch_contained` scope) is left to its handler, and a panic on any other
/// thread never touches the terminal. Hooks are process-global, so this guard
/// is what keeps a worker panic from tearing down a healthy TUI.
///
/// The directory is resolved **per panic** (`record_panic_live`) rather than
/// captured here: this hook chains ahead of `main`'s, so whichever resolution
/// it used would decide where the record lands, and pinning the TUI's startup
/// dir would split it from the notice's live read after an agent-dir change
/// (env-audit §D12).
pub(crate) fn install_panic_hook() {
    let previous_hook = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        let contained = CONTAINED_PANIC_DEPTH.with(|depth| depth.get() > 0);
        let owns = TUI_OWNS_TERMINAL.with(|owns| owns.get());
        if owns && !contained {
            let _ = cleanup_terminal();
        }
        pir_core::coding_agent::crash_log::record_panic_live(info);
        previous_hook(info);
    }));
}

// ---------------------------------------------------------------------------
// Worker bridge: the agent session runs on a dedicated thread.
// ---------------------------------------------------------------------------

#[cfg(test)]
mod pointer_mode_tests {
    use super::reset_pointer_modes;

    /// The teardown's LAST bytes must disable every pointer/focus reporting
    /// mode a console session can leave behind (`?1000`/`?1002`/`?1003`/
    /// `?1006`/`?1004`). ConPTY's child prologue enables focus reporting and
    /// conhost re-emits the SGR mouse enable on a late mode change, so the
    /// explicit disable is the only sequence the outer terminal honors.
    #[test]
    fn pointer_and_focus_modes_are_disabled_explicitly() {
        let mut out: Vec<u8> = Vec::new();
        reset_pointer_modes(&mut out).expect("in-memory write");
        assert_eq!(
            String::from_utf8(out).expect("ascii"),
            "\x1b[?1000l\x1b[?1002l\x1b[?1003l\x1b[?1006l\x1b[?1004l"
        );
    }
}
