use super::*;

/// Upper bound on the graceful termination window. The abort wakes the shell
/// tool's cancel branch, whose `ProcessTreeKill::terminate` is synchronous
/// (the Windows sweeps take ~150-300 ms, Unix is one `killpg`); the run then
/// settles and clears `run_active`. A wedged run still exits with the
/// conventional code.
pub(super) const SIGNAL_ABORT_GRACE: std::time::Duration = std::time::Duration::from_secs(2);

/// Process-termination state shared with the signal listeners.
///
/// This is deliberately NOT the per-prompt run signal: [`Self::signal`] only
/// aborts when the OS asks the process to terminate, while `ctx.abort()` from
/// an extension aborts the current prompt's own signal. The distinction is
/// what lets an extension abort settle normally (`agent_settled`, drain) and
/// continue with the next positional prompt instead of exiting the process.
#[derive(Debug)]
pub(super) struct PrintTermination {
    pub(super) signal: pir_ai_types::AbortSignal,
    pub(super) requested: AtomicBool,
    pub(super) exit_code: AtomicI32,
}

/// Abort the in-flight run, give it [`SIGNAL_ABORT_GRACE`] to settle (the tool
/// result, including the process-tree kill, is persisted during the run), then
/// exit with the signal's conventional code.
pub(super) async fn terminate_after_abort(
    termination: Arc<PrintTermination>,
    run_active: Arc<std::sync::atomic::AtomicBool>,
    name: &'static str,
    code: i32,
) -> ! {
    eprintln!("pir: terminated by {name}");
    termination.request(code);
    let deadline = std::time::Instant::now() + SIGNAL_ABORT_GRACE;
    while run_active.load(Ordering::SeqCst) && std::time::Instant::now() < deadline {
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    }
    std::process::exit(code);
}

/// Install the print host's termination handlers: each listener aborts the
/// in-flight run and then exits the process with the conventional code —
/// SIGTERM→143, SIGHUP→129 and SIGINT→130 (upstream print-mode.ts registers
/// SIGTERM/SIGHUP only and exits directly; pir adds the SIGINT abort and lets
/// the abort reach the foreground command's process tree). On Windows there is
/// no SIGTERM/SIGHUP delivery for `pir -p`; the console control events are
/// mapped instead: console close and Ctrl+Break → 143 (the SIGTERM analog),
/// Ctrl+C → 130 (the abort/SIGINT analog, 128+2). Session persistence is
/// per-message (`persist_message` sink), so the exit keeps every message
/// already streamed — the upstream `disposeRuntime` counterpart that pir needs
/// is the completed per-message writes themselves.
pub(super) fn install_signal_handlers(
    termination: Arc<PrintTermination>,
    run_active: Arc<std::sync::atomic::AtomicBool>,
) {
    #[cfg(unix)]
    {
        use tokio::signal::unix::{signal, SignalKind};
        for (kind, code, name) in [
            (SignalKind::terminate(), 143, "SIGTERM"),
            (SignalKind::hangup(), 129, "SIGHUP"),
            (SignalKind::interrupt(), 130, "SIGINT"),
        ] {
            let Ok(mut stream) = signal(kind) else {
                eprintln!("pir: cannot listen for {name}");
                continue;
            };
            let termination = Arc::clone(&termination);
            let run_active = Arc::clone(&run_active);
            tokio::spawn(async move {
                if stream.recv().await.is_some() {
                    terminate_after_abort(termination, run_active, name, code).await;
                }
            });
        }
    }
    #[cfg(windows)]
    {
        if let Ok(mut stream) = tokio::signal::windows::ctrl_close() {
            let termination = Arc::clone(&termination);
            let run_active = Arc::clone(&run_active);
            tokio::spawn(async move {
                if stream.recv().await.is_some() {
                    terminate_after_abort(termination, run_active, "console close", 143).await;
                }
            });
        }
        if let Ok(mut stream) = tokio::signal::windows::ctrl_break() {
            let termination = Arc::clone(&termination);
            let run_active = Arc::clone(&run_active);
            tokio::spawn(async move {
                if stream.recv().await.is_some() {
                    terminate_after_abort(termination, run_active, "ctrl-break", 143).await;
                }
            });
        }
        // `tokio::signal::ctrl_c()` is an async registration on this tokio
        // version; the abort (SIGINT) analog exits 130 (128+2).
        tokio::spawn(async move {
            if tokio::signal::ctrl_c().await.is_ok() {
                terminate_after_abort(termination, run_active, "ctrl-c", 130).await;
            }
        });
    }
}
