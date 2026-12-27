use super::*;

// ---------------------------------------------------------------------------
// Streaming partial results (upstream `emitOutputUpdate`)
// ---------------------------------------------------------------------------

/// Upstream `BASH_UPDATE_THROTTLE_MS` (renderers/bash.ts): minimum spacing
/// between streamed rolling-snapshot updates.
pub const UPDATE_THROTTLE_MS: u128 = 100;

/// Build the partial-result payload for a shell streaming update (upstream
/// `emitOutputUpdate`): `{content: [{type: "text", text}], details?, isError}`.
pub fn shell_update_payload(text: &str, details: Option<serde_json::Value>) -> serde_json::Value {
    let mut payload = serde_json::Map::new();
    payload.insert(
        "content".to_owned(),
        serde_json::json!([{ "type": "text", "text": text }]),
    );
    if let Some(details) = details {
        payload.insert("details".to_owned(), details);
    }
    payload.insert("isError".to_owned(), serde_json::json!(false));
    serde_json::Value::Object(payload)
}

/// Upstream `appendStatus`: ``text ? `${text}\n\n${status}` : status``.
pub fn append_status(text: &str, status: &str) -> String {
    if text.is_empty() {
        status.to_owned()
    } else {
        format!("{text}\n\n{status}")
    }
}

/// Spacing of the "still running" progress note emitted when a command has
/// produced no output for this long. Upstream has no heartbeat (its
/// `emitOutputUpdate` only fires when output arrived); pir's version is a
/// deliberate difference so a silent long-running command is visibly alive in
/// the TUI / extension `tool_execution_update` observers. The model is blocked
/// on the call either way; this never changes the tool result or the command.
pub const SHELL_HEARTBEAT_INTERVAL: std::time::Duration = std::time::Duration::from_secs(30);

/// Build the periodic progress update: the captured output so far (windowed
/// like a normal streaming snapshot) plus an elapsed-time status line.
pub fn shell_heartbeat_payload(
    capture: &ShellCapture,
    elapsed: std::time::Duration,
) -> serde_json::Value {
    // Borrowed tail: the heartbeat fires while a silent command runs, and the
    // window it renders allocates its own retained text below.
    let (max_lines, max_bytes) = tool_output_limits();
    let view = truncate_tail(&capture.tail_lossy(), max_lines, max_bytes);
    let status = format!(
        "Command still running ({}s elapsed, no new output for {}s)",
        elapsed.as_secs(),
        SHELL_HEARTBEAT_INTERVAL.as_secs()
    );
    shell_update_payload(&append_status(&view.content, &status), None)
}

/// Spawn a pipe reader feeding every read chunk to `on_chunk` until EOF: the
/// interleaved stdout/stderr capture loop shared by the shell tools (the
/// 8KiB read buffer and the Ok(0)/Err stop conditions match upstream's
/// OutputAccumulator consumers).
pub fn spawn_pipe_reader<R, F>(mut pipe: R, on_chunk: F) -> tokio::task::JoinHandle<()>
where
    R: tokio::io::AsyncRead + Unpin + Send + 'static,
    F: FnMut(&[u8]) + Send + 'static,
{
    let mut on_chunk = on_chunk;
    tokio::spawn(async move {
        use tokio::io::AsyncReadExt;
        let mut buf = [0u8; 8192];
        loop {
            match pipe.read(&mut buf).await {
                Ok(0) | Err(_) => break,
                Ok(n) => on_chunk(&buf[..n]),
            }
        }
    })
}

/// The outcome of [`drive_shell_to_exit`].
pub(in crate::coding_agent::tools) struct ShellExit {
    /// The child's exit result (after any timeout/abort reap).
    pub(in crate::coding_agent::tools) status: std::io::Result<std::process::ExitStatus>,
    pub(in crate::coding_agent::tools) aborted: bool,
    pub(in crate::coding_agent::tools) timed_out: bool,
    /// Whether the shell's own `wait` resolved BEFORE the deadline fired.
    /// Upstream captures the same fact as `shellExitedAfterMs` on the child's
    /// `exit` event (bash.ts:152-155) and reports it only then: a timeout that
    /// killed a still-running shell must not claim the shell exited early.
    pub(in crate::coding_agent::tools) exited_before_deadline: bool,
    /// How long the shell itself ran, captured the moment its `wait` resolved.
    /// Upstream records this on `exit` (`shellExitedAfterMs`), so a timeout
    /// can report a shell that finished before the deadline whose background
    /// processes kept the pipes open (bash.ts:152-155, :191-195).
    pub(in crate::coding_agent::tools) shell_ran_for: std::time::Duration,
}

impl ShellExit {
    /// The exit code for the shared result builder: abort/timeout carry none,
    /// and a signal-killed shell maps to the shell convention 128+signal
    /// (upstream bash.ts `signalCode`).
    pub(in crate::coding_agent::tools) fn exit_code(&self) -> Option<i64> {
        if self.aborted || self.timed_out {
            return None;
        }
        self.resolved_exit_code()
    }

    /// The shell's own exit code regardless of timeout/abort — what upstream's
    /// timeout path reports through `ShellTimeoutError.shellExit`, using the
    /// same 128+signal fallback and `1` for "nothing at all".
    pub(in crate::coding_agent::tools) fn resolved_exit_code(&self) -> Option<i64> {
        let status = self.status.as_ref().ok();
        let mut code = status.and_then(|status| status.code()).map(i64::from);
        if code.is_none() {
            code = map_signal_exit_code(status);
        }
        code
    }

    /// `Some((code, seconds))` only for a timeout whose shell had already
    /// exited — the status line reports it as upstream does
    /// (`ShellTimeoutError.shellExit`, bash.ts:103-111).
    pub(in crate::coding_agent::tools) fn timeout_shell_exit(&self) -> Option<(i64, f64)> {
        if !self.timed_out || !self.exited_before_deadline {
            return None;
        }
        let code = self.resolved_exit_code()?;
        // Upstream `Math.round(ms / 100) / 10`: whole tenths of a second.
        let tenths = (self.shell_ran_for.as_millis() as f64) / 100.0;
        Some((code, tenths.round() / 10.0))
    }
}

/// Wait for a spawned shell to finish while streaming throttled snapshots.
///
/// This is the heart of both shell tools: it wakes on process exit instead of
/// polling, kills the descendant tree on timeout/abort, drains a
/// still-writing-but-detached grandchild through a bounded quiet window, and
/// flushes one final snapshot. The caller only computes the exit code and
/// builds the result.
///
/// `on_update` receives the initial empty snapshot when `emit_initial` is
/// true (the bash pool fallback already emitted it), then rolling snapshots
/// and silent-command heartbeats.
#[allow(clippy::too_many_arguments)]
pub(in crate::coding_agent::tools) async fn drive_shell_to_exit(
    child: &mut tokio::process::Child,
    tree_kill: &mut TreeKillGuard,
    capture: &std::sync::Arc<std::sync::Mutex<ShellCapture>>,
    out_task: tokio::task::JoinHandle<()>,
    err_task: tokio::task::JoinHandle<()>,
    on_update: Option<&crate::agent::tool_execution::ToolUpdateFn>,
    started_at: std::time::Instant,
    timeout_secs: Option<f64>,
    signal: Option<&pir_ai_types::AbortSignal>,
    emit_initial: bool,
) -> ShellExit {
    let deadline = timeout_secs
        .map(|secs| std::time::Instant::now() + std::time::Duration::from_secs_f64(secs));
    let mut timed_out = false;
    let mut aborted = false;
    // Upstream `shellExitedAfterMs` (bash.ts:152-155): the moment the shell
    // itself resolved, needed by the timeout line when background processes —
    // not the shell — are what kept the call alive.
    let mut shell_ran_for: Option<std::time::Duration> = None;
    // Live partial-result streaming (upstream `emitOutputUpdate` with
    // BASH_UPDATE_THROTTLE_MS).
    let mut last_update_total = 0usize;
    // Heartbeat clock: reset whenever an output snapshot is emitted, so a note
    // only appears after a full silent interval.
    let mut last_heartbeat_at = std::time::Instant::now();
    if emit_initial {
        if let Some(emit) = on_update {
            let mut initial = serde_json::Map::new();
            initial.insert("content".to_owned(), serde_json::json!([]));
            emit(serde_json::Value::Object(initial));
        }
    }
    let update_period = std::time::Duration::from_millis(UPDATE_THROTTLE_MS as u64);
    let mut update_ticker =
        tokio::time::interval_at(tokio::time::Instant::now() + update_period, update_period);
    update_ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    let deadline_wait = async {
        match deadline {
            Some(deadline) => {
                tokio::time::sleep_until(tokio::time::Instant::from_std(deadline)).await
            }
            None => std::future::pending::<()>().await,
        }
    };
    tokio::pin!(deadline_wait);
    let abort_wait = async {
        match signal {
            Some(signal) => signal.cancelled().await,
            None => std::future::pending::<()>().await,
        }
    };
    tokio::pin!(abort_wait);
    // `child.wait()` borrows the child mutably, so it is scoped to this block;
    // the timeout/abort kill runs once the borrow is dropped.
    let wait_status = {
        let wait = child.wait();
        tokio::pin!(wait);
        let mut status = None;
        loop {
            tokio::select! {
                biased;
                result = &mut wait => {
                    shell_ran_for = Some(started_at.elapsed());
                    status = Some(result);
                    break;
                }
                _ = &mut abort_wait => {
                    aborted = true;
                    break;
                }
                _ = &mut deadline_wait => {
                    timed_out = true;
                    break;
                }
                _ = update_ticker.tick() => {
                    // Stream a throttled rolling snapshot when new output
                    // arrived; if nothing arrived for a full heartbeat
                    // interval, emit a "still running" note carrying the
                    // output so far.
                    if let Some(emit) = on_update {
                        let snapshot = capture
                            .lock()
                            .unwrap_or_else(std::sync::PoisonError::into_inner)
                            .update_snapshot(&mut last_update_total);
                        match snapshot {
                            Some(payload) => {
                                emit(payload);
                                last_heartbeat_at = std::time::Instant::now();
                            }
                            None if last_heartbeat_at.elapsed() >= SHELL_HEARTBEAT_INTERVAL => {
                                let guard = capture
                                    .lock()
                                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                                emit(shell_heartbeat_payload(&guard, started_at.elapsed()));
                                drop(guard);
                                last_heartbeat_at = std::time::Instant::now();
                            }
                            None => {}
                        }
                    }
                }
            }
        }
        status
    };
    if wait_status.is_none() {
        // Upstream `killProcessTree`: the whole descendant tree dies, not just
        // the shell. The sweep is dispatched first (the MSYS walk needs the
        // root's table entry) but does not block this async path.
        tree_kill.terminate();
        let _ = child.start_kill();
    }
    // Upstream `waitForChildProcess` (utils/child-process.ts:88-97): after the
    // child exited (or the timeout/abort kill fired), the pipe readers must
    // NOT be joined unconditionally — a detached grandchild that inherited the
    // stdout/stderr write ends holds them open forever, and the join would
    // block past the timeout (which is no longer being polled here). Wait a
    // bounded quiet window, re-armed on every captured chunk so a still-writing
    // descendant is drained; when it expires, abort the readers (cancelling at
    // the pending `read` drops the pipes, closing the read ends) and proceed
    // with whatever was captured. The absolute cap bounds the re-arming window:
    // a descendant that keeps writing cannot extend the drain past it.
    //
    // The deadline keeps running through this drain — that is the one case
    // upstream reports on TOP of the plain timeout line (bash.ts:424-429): the
    // shell exited before the deadline and only the descendant's writes kept
    // the call alive, so firing here must set `timed_out` (not just stop
    // draining) or the run would report the shell's exit code as success.
    let exit_at = std::time::Instant::now();
    loop {
        // An abort that lands after the shell itself exited still cancels the
        // call: the drain may be waiting on a descendant that inherited the
        // pipes. Treat it exactly like the pre-exit abort path (kill the tree,
        // report aborted) instead of returning the shell's exit code as a
        // success once the quiet window expires.
        if signal.as_ref().is_some_and(|signal| signal.is_aborted()) {
            aborted = true;
            tree_kill.terminate();
            break;
        }
        if out_task.is_finished() && err_task.is_finished() {
            break;
        }
        let last_data = capture
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .last_chunk_at();
        let now = std::time::Instant::now();
        if deadline.is_some_and(|deadline| now >= deadline) {
            timed_out = true;
            tree_kill.terminate();
            break;
        }
        // A quiet pipe is only evidence that the call is done when nothing else
        // can change the verdict:
        //
        // * With a deadline still ahead, staying quiet must NOT end the drain.
        //   The shell has exited but a descendant inherited the write ends, and
        //   whether it keeps writing decides between success and a timeout. A
        //   slow MSYS start-up can leave well under a quiet window between the
        //   shell's exit and the deadline, so exiting here reported the shell's
        //   `0` as success while the descendant was still running.
        // * Once the deadline is spent the loop above has already reported the
        //   timeout, so a quiet pipe simply means the last chunk landed.
        // * With no deadline at all, the quiet window is the only bound: nothing
        //   can turn the call into a timeout, so a chatty daemon does not get to
        //   extend it.
        let deadline_still_ahead = deadline.is_some_and(|deadline| now < deadline);
        if now.duration_since(exit_at) >= EXIT_STDIO_ABSOLUTE_CAP
            || (!deadline_still_ahead
                && now.duration_since(exit_at.max(last_data)) >= EXIT_STDIO_GRACE)
        {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(5)).await;
    }
    out_task.abort();
    err_task.abort();
    let _ = tokio::join!(out_task, err_task);
    // Final snapshot flush (upstream `finishOutput`'s emit).
    if let Some(emit) = on_update {
        let payload = capture
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .update_snapshot(&mut last_update_total);
        if let Some(payload) = payload {
            emit(payload);
        }
    }
    // The wait resolved in the select above when the child exited on its own;
    // a timeout/abort kill still needs its reaping wait.
    let status = match wait_status {
        Some(status) => status,
        None => child.wait().await,
    };
    // Past this point the run is over on its own terms: intentionally
    // backgrounded descendants keep running (upstream kills only on
    // abort/timeout), so the RAII guard must not fire at scope exit.
    tree_kill.disarm();
    ShellExit {
        status,
        aborted,
        timed_out,
        // `shell_ran_for` is only set by the `wait` arm above, i.e. when the
        // shell's own exit won the race against the deadline (upstream's
        // `exit` event before the timeout handle fires).
        exited_before_deadline: shell_ran_for.is_some(),
        shell_ran_for: shell_ran_for.unwrap_or_else(|| started_at.elapsed()),
    }
}

/// Apply the PI_* session environment for a spawned shell child (upstream
/// `resolveSpawnContext`, bash.ts:193-209): previous values are always cleared
/// first, then what the session context carries is re-exposed.
///
/// `base_path` is a `PATH` the caller already queued on the command (the MSYS
/// shim override); the `pir` binary's directory is prepended to it rather than
/// replacing it.
pub fn apply_session_env(
    spawn: &mut tokio::process::Command,
    session_env: Option<&crate::agent::tool_execution::ToolSessionEnv>,
    base_path: Option<&str>,
) {
    // PowerShell's `PATH` is a native Windows list: the previous native
    // prepend stays byte-identical there.
    apply_session_env_with(spawn, session_env, base_path, PathDialect::Native);
}

/// [`apply_session_env`] with an explicit `PATH` dialect for the consuming
/// shell: the bash spawn sites pass [`PathDialect::Posix`] so a POSIX-spelled
/// base is never mixed with a native prepend (PIR-BIN-076).
pub fn apply_session_env_with(
    spawn: &mut tokio::process::Command,
    session_env: Option<&crate::agent::tool_execution::ToolSessionEnv>,
    base_path: Option<&str>,
    dialect: PathDialect,
) {
    for name in [
        "PI_SESSION_ID",
        "PI_SESSION_FILE",
        "PI_PROVIDER",
        "PI_MODEL",
        "PI_REASONING_LEVEL",
    ] {
        spawn.env_remove(name);
    }
    if let Some(env) = session_env {
        if let Some(session_id) = env.session_id.as_deref().filter(|id| !id.is_empty()) {
            spawn.env("PI_SESSION_ID", session_id);
        }
        if let Some(session_file) = &env.session_file {
            spawn.env("PI_SESSION_FILE", session_file);
        }
        spawn.env("PI_PROVIDER", &env.model.provider);
        spawn.env("PI_MODEL", &env.model.id);
        spawn.env("PI_REASONING_LEVEL", env.thinking.wire_key());
    }
    apply_pir_bin_env(spawn, base_path, dialect);
}

/// The PI_* session variables as an environment-override map for backends
/// that receive an explicit environment instead of inheriting the process one
/// (the remote bash arm and pluggable [`BashOperations`]). `None` removes a
/// variable, mirroring upstream's delete-then-set order so an inherited value
/// can never leak into the child.
pub fn session_env_overrides(
    session_env: Option<&crate::agent::tool_execution::ToolSessionEnv>,
) -> std::collections::BTreeMap<String, Option<String>> {
    let mut env = std::collections::BTreeMap::new();
    env.insert("PI_SESSION_ID".to_string(), None);
    env.insert("PI_SESSION_FILE".to_string(), None);
    env.insert("PI_PROVIDER".to_string(), None);
    env.insert("PI_MODEL".to_string(), None);
    env.insert("PI_REASONING_LEVEL".to_string(), None);
    if let Some(session) = session_env {
        if let Some(session_id) = session.session_id.as_deref().filter(|id| !id.is_empty()) {
            env.insert("PI_SESSION_ID".to_string(), Some(session_id.to_owned()));
        }
        if let Some(session_file) = &session.session_file {
            env.insert(
                "PI_SESSION_FILE".to_string(),
                Some(session_file.to_string_lossy().into_owned()),
            );
        }
        env.insert(
            "PI_PROVIDER".to_string(),
            Some(session.model.provider.to_string()),
        );
        env.insert("PI_MODEL".to_string(), Some(session.model.id.clone()));
        env.insert(
            "PI_REASONING_LEVEL".to_string(),
            Some(session.thinking.wire_key().to_string()),
        );
    }
    env
}

/// Which spelling the `PATH` a child receives must use.
///
/// The value is a shell-consumer property, not a platform property: the bash
/// tool and its pooled member consume a POSIX/MSYS list, the PowerShell tool
/// consumes a native Windows list.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PathDialect {
    /// A POSIX/MSYS shell (`bash`, the pooled member, the embedded shell):
    /// entries separated by `:`, drives as `/c/...`.
    Posix,
    /// A native Windows program (PowerShell): entries separated by `;`,
    /// drives as `C:\...`.
    Native,
}

/// Whether a Windows `PATH` value is in the MSYS/POSIX spelling a real MSYS
/// bash consumes (`/mingw64/bin:/usr/bin:/c/...`).
///
/// The shim spawn ([`msys_shim_spawn_target`]) always produces such a list,
/// but an ambient `PATH` is POSIX-spelled too when `pir` itself was launched
/// from Git Bash — and that per-call arm had the same hybrid defect
/// (PIR-BIN-076, measured). A native Windows PATH never starts with `/` and a
/// POSIX PATH never contains `;` (MSYS separates with `:`), so the two shapes
/// are unambiguous.
#[cfg(windows)]
pub(super) fn is_msys_posix_path(value: &str) -> bool {
    !value.contains(';') && value.starts_with('/')
}

/// Compose the child `PATH` from the `pir` binary's directory plus `existing`
/// in ONE spelling.
///
/// `PIR_BIN` itself is always a native path (that is what `exec` and
/// PowerShell need), but the shell consuming `PATH` is not necessarily native:
/// [`msys_shim_spawn_target`] hands a spawn a POSIX-spelled list, and MSYS
/// cannot convert a hybrid (`C:\…\bin;/mingw64/bin:/usr/bin:/c/...`) back to a
/// native PATH. A native child then sees a mangled list (`C;C:\…;\mingw64\bin`)
/// and cannot resolve ANY program by name — `spawnSync node ENOENT` for the
/// dominant Windows toolchain (PIR-BIN-076; measured: the same entries with
/// only the prepend's spelling changed resolve fine).
///
/// For a [`PathDialect::Posix`] consumer the base's own spelling decides the
/// prepend: a POSIX base gets the directory converted with
/// [`msys_path_from_windows`] and joined with `:`; a native base keeps the
/// native spelling joined with `;` (MSYS converts a pure native path itself, so
/// that case was already correct). A [`PathDialect::Native`] consumer keeps the
/// previous native join byte-for-byte.
pub fn compose_pir_bin_path(
    directory: &std::path::Path,
    existing: &std::ffi::OsStr,
    dialect: PathDialect,
) -> std::ffi::OsString {
    #[cfg(windows)]
    if dialect == PathDialect::Posix {
        if let Some(existing_text) = existing.to_str() {
            if is_msys_posix_path(existing_text) {
                let directory_text = msys_path_from_windows(&directory.to_string_lossy());
                return std::ffi::OsString::from(format!("{directory_text}:{existing_text}"));
            }
        }
    }
    #[cfg(not(windows))]
    let _ = dialect;
    let mut entries = vec![directory.to_path_buf()];
    entries.extend(std::env::split_paths(existing));
    match std::env::join_paths(entries) {
        Ok(joined) => joined,
        Err(_) => {
            // A path component contains the platform separator: fall back to
            // plain concatenation rather than dropping the prepend.
            let separator = if cfg!(windows) { ';' } else { ':' };
            let mut joined = directory.as_os_str().to_os_string();
            joined.push(separator.to_string());
            joined.push(existing);
            joined
        }
    }
}

/// Expose the running `pir` binary to the child shell: `PIR_BIN` holds its
/// absolute path and the binary's directory is prepended to the child `PATH`,
/// so a command can call `pir grep|sed …` directly.
///
/// The prepend follows `dialect` ([`compose_pir_bin_path`]), so a POSIX shell
/// never receives a `;`+`:` hybrid.
pub fn apply_pir_bin_env(
    spawn: &mut tokio::process::Command,
    base_path: Option<&str>,
    dialect: PathDialect,
) {
    let Ok(executable) = std::env::current_exe() else {
        return;
    };
    spawn.env("PIR_BIN", &executable);
    let Some(directory) = executable.parent() else {
        return;
    };
    let existing = base_path
        .map(std::ffi::OsString::from)
        .or_else(|| std::env::var_os("PATH"));
    let Some(existing) = existing else {
        spawn.env("PATH", directory);
        return;
    };
    spawn.env("PATH", compose_pir_bin_path(directory, &existing, dialect));
}

/// Upstream `bashOutputSchema`: the structured result for programmatic
/// callers, shared by the bash and powershell tools (upstream builds the
/// PowerShell tool's schema from the same definition). A non-zero exit code is
/// an error result for the model, but scripts still resolve to this value.
pub fn shell_output_schema() -> serde_json::Value {
    serde_json::json!({
        "type": "object",
        "properties": {
            "output": { "type": "string", "description": "Combined stdout and stderr, possibly truncated" },
            "truncated": { "type": "boolean" },
            "full_output_path": { "type": "string", "description": "Full output, when truncated" },
            "full_output_error": {
                "type": "string",
                "description": "Why the full-output file could not be written, when truncation lost output"
            },
            "exit_code": { "type": "number" },
            "wall_time_seconds": { "type": "number" }
        },
        "required": ["output", "truncated", "exit_code", "wall_time_seconds"]
    })
}
