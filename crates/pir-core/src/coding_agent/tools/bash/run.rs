use super::*;

/// The remote arm of the bash tool (the env indirection layer's `Some`
/// branch): the command runs through `RemoteExecutionEnv::exec` on the other
/// machine, and its streamed output feeds the *same* [`ShellCapture`] and
/// [`finalize_shell_result`] the local arm uses, so the model-visible result
/// (rolling tail, truncation footer, status line, structured content) is
/// identical for identical output.
///
/// Deltas from the local arm, all consequences of the command running
/// elsewhere:
/// * the working directory is the environment's own (`RemoteExecutionEnv`
///   root, i.e. `hello.cwd` or `PI_ENV_REMOTE_CWD`), and "does not exist" is
///   checked through the daemon's `lstat`;
/// * the shell is the **remote** machine's: the settings `shellPath` names
///   this machine's shell and is local-arm only (upstream feeds it only to
///   `createLocalBashOperations`), so the daemon resolves its own unless
///   `PI_ENV_REMOTE_SHELL_PATH` configures one (the construction-option
///   analogue of upstream `RemoteExecutionEnvOptions.shellPath`, which
///   upstream leaves to its caller — `env_client::selection` is that caller);
/// * timeout and abort are the daemon's (`timeout` / `aborted` error frames),
///   not a local `ProcessTreeKill`;
/// * the full-output file of a truncated run stays on **this** machine, as
///   upstream coding-agent's does: its `executeBashWithOperations` wraps *any*
///   `BashOperations`, remote ones included, in a client-side accumulator and
///   creates the temp file under this process's `tmpdir()`
///   (`core/bash-executor.ts:11,66` for extensions,
///   `core/tools/output-accumulator.ts:249` for the tool). The daemon's
///   `spill` option and `spillPath` reply belong to `packages/durable`'s bash
///   tool, which pir does not port. Upstream's consequence is kept: a
///   truncated run's footer points at a path *this* machine can read, which
///   the remote `read` tool cannot fetch.
pub(super) async fn run_remote_bash(
    environment: std::sync::Arc<crate::env_client::RemoteExecutionEnv>,
    command: &str,
    timeout_secs: Option<f64>,
    timeout_from_setting: bool,
    session_env: Option<&crate::agent::tool_execution::ToolSessionEnv>,
    on_update: Option<crate::agent::tool_execution::ToolUpdateFn>,
    signal: Option<pir_ai_types::AbortSignal>,
) -> ToolResult {
    let started_at = std::time::Instant::now();
    let cwd = match environment.root().await {
        Ok(cwd) => cwd,
        Err(error) => return ToolResult::error(format!("Command failed: {}", error.message)),
    };
    // The abort signal rides the env client's Context: the connection sends
    // its cancel frame on `signal.cancelled()` and the daemon answers with an
    // `aborted` error frame (previously dropped here, so Esc/Ctrl+C could not
    // stop a remote command).
    let context = crate::env_client::Context::new(signal.clone());
    // The local arm's `cwd.is_dir()` check, through the daemon.
    let is_directory = matches!(
        environment.file_info(&cwd, &context).await,
        Ok(info) if info.kind == crate::env_client::FileKind::Directory
    );
    if !is_directory {
        return ToolResult::error(format!("Working directory '{cwd}' does not exist"));
    }
    // PI_* session environment (upstream `resolveSpawnContext`): every
    // variable is cleared first, then the session's values are set.
    let env = session_env_overrides(session_env);
    let capture = std::sync::Arc::new(std::sync::Mutex::new(ShellCapture::new(
        2 * tool_output_max_bytes(),
    )));
    // Live partial-result streaming (upstream `emitOutputUpdate` with
    // BASH_UPDATE_THROTTLE_MS): the initial empty snapshot attaches the
    // running tool, then throttled rolling snapshots follow from the output
    // callback.
    if let Some(emit) = &on_update {
        let mut initial = serde_json::Map::new();
        initial.insert("content".to_owned(), serde_json::json!([]));
        emit(serde_json::Value::Object(initial));
    }
    let capture_for_output = capture.clone();
    let update_sink = on_update.clone();
    let update_total = std::sync::Arc::new(std::sync::Mutex::new(0usize));
    let update_total_for_output = update_total.clone();
    let update_at = std::sync::Arc::new(std::sync::Mutex::new(std::time::Instant::now()));
    let update_at_for_output = update_at.clone();
    let on_output: crate::env_client::OutputFn = std::sync::Arc::new(move |text: &str, _info| {
        let mut guard = capture_for_output
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        guard.append(text.as_bytes());
        let Some(emit) = &update_sink else {
            return;
        };
        let due = update_at_for_output
            .lock()
            .map(|at| at.elapsed().as_millis() >= UPDATE_THROTTLE_MS)
            .unwrap_or(false);
        if !due {
            return;
        }
        let mut total = update_total_for_output
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(payload) = guard.update_snapshot(&mut total) {
            emit(payload);
        }
        drop(total);
        if let Ok(mut at) = update_at_for_output.lock() {
            *at = std::time::Instant::now();
        }
    });
    let options = crate::env_client::ExecOptions {
        cwd: Some(cwd),
        env,
        inherit_env: Some(true),
        timeout_secs,
        // Upstream coding-agent never asks its environment to spill, remote or
        // not (see the `run_remote_bash` delta note): the local `ShellCapture`
        // owns the full-output file, like upstream's client-side
        // `OutputAccumulator`.
        spill: None,
        window: None,
        on_output: Some(on_output),
    };
    let exec_command = crate::env_client::ExecCommand::Shell(command.to_string());
    let exec = environment.exec(&exec_command, &options, &context);
    tokio::pin!(exec);
    // Silent-command heartbeat (the local arms' `SHELL_HEARTBEAT_INTERVAL`
    // note): the daemon enforces the timeout; this only keeps a silent remote
    // command visibly alive. The capture's last-chunk instant resets it.
    let mut heartbeat_ticker = tokio::time::interval_at(
        tokio::time::Instant::now() + SHELL_HEARTBEAT_INTERVAL,
        SHELL_HEARTBEAT_INTERVAL,
    );
    heartbeat_ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    let result = loop {
        tokio::select! {
            result = &mut exec => break result,
            _ = heartbeat_ticker.tick() => {
                if let Some(emit) = &on_update {
                    let guard = capture
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner);
                    if guard.last_chunk_at().elapsed() >= SHELL_HEARTBEAT_INTERVAL {
                        emit(shell_heartbeat_payload(&guard, started_at.elapsed()));
                    }
                }
            }
        }
    };
    // Final snapshot flush (upstream `finishOutput`'s emit).
    let mut guard = capture
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    if let Some(emit) = &on_update {
        let mut total = update_total
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(payload) = guard.update_snapshot(&mut total) {
            emit(payload);
        }
    }
    match result {
        Ok(executed) => finalize_shell_result(
            &mut guard,
            started_at,
            Some(executed.exit_code),
            false,
            false,
            ShellTimeoutReport {
                secs: timeout_secs,
                from_setting: timeout_from_setting,
                ..ShellTimeoutReport::default()
            },
        ),
        Err(error) => match error.code {
            crate::env_client::ExecutionErrorCode::Aborted => finalize_shell_result(
                &mut guard,
                started_at,
                None,
                true,
                false,
                ShellTimeoutReport {
                    secs: timeout_secs,
                    from_setting: timeout_from_setting,
                    ..ShellTimeoutReport::default()
                },
            ),
            crate::env_client::ExecutionErrorCode::Timeout => finalize_shell_result(
                &mut guard,
                started_at,
                None,
                false,
                true,
                ShellTimeoutReport {
                    secs: timeout_secs,
                    from_setting: timeout_from_setting,
                    ..ShellTimeoutReport::default()
                },
            ),
            _ => ToolResult::error(format!("Command failed: {}", error.message)),
        },
    }
}

/// The command and per-call knobs one injected bash backend runs with.
pub struct BashRun<'a> {
    pub operations: std::sync::Arc<dyn BashOperations>,
    pub command: &'a str,
    pub cwd: &'a std::path::Path,
    pub timeout_secs: Option<f64>,
    pub timeout_from_setting: bool,
    pub session_env: Option<std::sync::Arc<crate::agent::tool_execution::ToolSessionEnv>>,
    pub on_update: Option<crate::agent::tool_execution::ToolUpdateFn>,
    pub signal: Option<pir_ai_types::AbortSignal>,
}

/// The pluggable-backend arm of the bash tool: the command runs through an
/// injected [`BashOperations`] while this side owns the rolling capture,
/// streaming updates, truncation footer and structured content — the same
/// shaping as the local and remote arms, so a backend only has to stream
/// bytes and report an exit code.
pub async fn run_with_operations(run: BashRun<'_>) -> ToolResult {
    let BashRun {
        operations,
        command,
        cwd,
        timeout_secs,
        timeout_from_setting,
        session_env,
        on_update,
        signal,
    } = run;
    let started_at = std::time::Instant::now();
    let capture = std::sync::Arc::new(std::sync::Mutex::new(ShellCapture::new(
        2 * tool_output_max_bytes(),
    )));
    if let Some(emit) = &on_update {
        let mut initial = serde_json::Map::new();
        initial.insert("content".to_owned(), serde_json::json!([]));
        emit(serde_json::Value::Object(initial));
    }
    let update_total = std::sync::Arc::new(std::sync::Mutex::new(0usize));
    let update_at = std::sync::Arc::new(std::sync::Mutex::new(std::time::Instant::now()));
    let capture_for_output = capture.clone();
    let update_sink = on_update.clone();
    let update_total_for_output = update_total.clone();
    let update_at_for_output = update_at.clone();
    let on_data: BashDataCallback = std::sync::Arc::new(move |bytes: &[u8]| {
        let mut guard = capture_for_output
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        guard.append(bytes);
        let Some(emit) = &update_sink else {
            return;
        };
        let due = update_at_for_output
            .lock()
            .map(|at| at.elapsed().as_millis() >= UPDATE_THROTTLE_MS)
            .unwrap_or(false);
        if !due {
            return;
        }
        let mut total = update_total_for_output
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(payload) = guard.update_snapshot(&mut total) {
            emit(payload);
        }
        drop(total);
        if let Ok(mut at) = update_at_for_output.lock() {
            *at = std::time::Instant::now();
        }
    });
    let options = BashExecOptions {
        on_data,
        signal: signal.clone(),
        timeout: timeout_secs,
        env: session_env_overrides(session_env.as_deref()),
    };
    let exec = operations.exec(command, cwd, options);
    tokio::pin!(exec);
    let mut heartbeat_ticker = tokio::time::interval_at(
        tokio::time::Instant::now() + SHELL_HEARTBEAT_INTERVAL,
        SHELL_HEARTBEAT_INTERVAL,
    );
    heartbeat_ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    let result = loop {
        tokio::select! {
            result = &mut exec => break result,
            _ = heartbeat_ticker.tick() => {
                if let Some(emit) = &on_update {
                    let guard = capture
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner);
                    if guard.last_chunk_at().elapsed() >= SHELL_HEARTBEAT_INTERVAL {
                        emit(shell_heartbeat_payload(&guard, started_at.elapsed()));
                    }
                }
            }
        }
    };
    let mut guard = capture
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    if let Some(emit) = &on_update {
        let mut total = update_total
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(payload) = guard.update_snapshot(&mut total) {
            emit(payload);
        }
    }
    match result {
        Ok(exit_code) => finalize_shell_result(
            &mut guard,
            started_at,
            exit_code,
            false,
            false,
            ShellTimeoutReport {
                secs: timeout_secs,
                from_setting: timeout_from_setting,
                ..ShellTimeoutReport::default()
            },
        ),
        Err(message) if message == "aborted" => finalize_shell_result(
            &mut guard,
            started_at,
            None,
            true,
            false,
            ShellTimeoutReport {
                secs: timeout_secs,
                from_setting: timeout_from_setting,
                ..ShellTimeoutReport::default()
            },
        ),
        Err(message) if message.starts_with("timeout:") => {
            let reported = message
                .split_once(':')
                .and_then(|(_, value)| value.trim().parse::<f64>().ok())
                .or(timeout_secs);
            finalize_shell_result(
                &mut guard,
                started_at,
                None,
                false,
                true,
                ShellTimeoutReport {
                    secs: reported,
                    from_setting: timeout_from_setting,
                    ..ShellTimeoutReport::default()
                },
            )
        }
        Err(message) => ToolResult::error(message),
    }
}

/// A signal-killed shell has no exit code: upstream reports the standard
/// shell convention 128+signal (bash.ts `signalCode`) so callers do not
/// mistake the termination for a successful command.
#[cfg(unix)]
pub(super) fn map_signal_exit_code(status: Option<&std::process::ExitStatus>) -> Option<i64> {
    use std::os::unix::process::ExitStatusExt;
    status
        .and_then(|s| s.signal())
        .map(|sig| 128 + i64::from(sig))
}

/// Non-Unix: no signal mapping (upstream reports no exit code).
#[cfg(not(unix))]
pub(super) fn map_signal_exit_code(_status: Option<&std::process::ExitStatus>) -> Option<i64> {
    None
}

/// The timeout fields of a finished shell run: the deadline the call ran
/// under (with its provenance) and the shell's own exit after a timeout
/// (upstream `ShellTimeoutError`'s `shellExit` detail). Grouped because the
/// per-call and pooled paths pass them through unchanged.
#[derive(Debug, Clone, Copy, Default)]
pub(in crate::coding_agent::tools) struct ShellTimeoutReport {
    /// `(exitCode, afterSeconds)` when the shell exited before the deadline
    /// but background processes kept writing until the timeout.
    pub shell_exit: Option<(i64, f64)>,
    /// The deadline in seconds (`None` = no deadline configured).
    pub secs: Option<f64>,
    /// Whether the deadline came from the `timeout` setting rather than the
    /// call's own argument.
    pub from_setting: bool,
}

/// Build the final [`ToolResult`] for a finished shell run — shared by the
/// per-call spawn path and the pooled path so both produce byte-identical
/// `content` / `details` / `structuredContent` (upstream bash.ts
/// `formatOutput` + the structured-content shaping).
pub(super) fn finalize_shell_result(
    capture: &mut ShellCapture,
    started_at: std::time::Instant,
    exit_code: Option<i64>,
    aborted: bool,
    timed_out: bool,
    timeout: ShellTimeoutReport,
) -> ToolResult {
    let (max_lines, max_bytes) = tool_output_limits();
    finalize_shell_result_with_limits(
        capture,
        started_at,
        exit_code,
        aborted,
        timed_out,
        timeout,
        ShellDisplayLimits {
            max_lines,
            max_bytes,
        },
    )
}

/// Display limits for one shell result: the bash tool reads them from its
/// settings-driven knobs, PowerShell passes its own fixed defaults.
#[derive(Debug, Clone, Copy)]
pub(in crate::coding_agent::tools) struct ShellDisplayLimits {
    pub max_lines: usize,
    pub max_bytes: usize,
}

/// [`finalize_shell_result`] with explicit display limits: the PowerShell tool
/// shares this builder with its own fixed `DEFAULT_MAX_LINES`/`DEFAULT_MAX_BYTES`
/// (it does not read the bash tool's settings-driven limits).
pub(in crate::coding_agent::tools) fn finalize_shell_result_with_limits(
    capture: &mut ShellCapture,
    started_at: std::time::Instant,
    exit_code: Option<i64>,
    aborted: bool,
    timed_out: bool,
    timeout: ShellTimeoutReport,
    limits: ShellDisplayLimits,
) -> ToolResult {
    let content = capture.tail_string();
    // 状态条附在输出之后（上游 appendStatus 语义）。
    let status_line = if aborted {
        Some("Command aborted".to_owned())
    } else if timed_out {
        Some(format_command_timed_out(
            timeout.secs,
            timeout.from_setting,
            timeout.shell_exit,
        ))
    } else {
        match exit_code {
            None => Some("Command terminated without an exit code".to_owned()),
            Some(0) => None,
            Some(code) => Some(format!("Command exited with code {code}")),
        }
    };
    // Raw captured output only; the status line is appended AFTER
    // truncation in the result branches below (upstream
    // `appendStatus` runs post-`truncateTail`). Folding it into
    // `text` here as well appended it twice.
    let text = content;

    // Structured content for programmatic callers (upstream
    // bashOutputSchema): full output up to 1MB, exit code, wall time.
    // Aborted/timed-out runs throw upstream and carry no structured
    // content, so only the completed paths set it.
    //
    // SIZE SHAPE of one large truncated result (measured on a real 5 000-row
    // run: `scripts/tui_conpty/out/w16k-final/s49_long_output_spill_expand`).
    // The same body travels in three fields of the result:
    //   * `content` — retained tail + `[Showing lines …]` footer (51 337 B).
    //     The model-facing text and every reader's body: provider requests,
    //     the TUI (collapsed/expanded/ctrl+o), replay, `/export`, compaction.
    //   * `details.truncation.content` — the same tail without the footer
    //     (51 183 B), from `TruncationResult::to_details_json`. Upstream
    //     `BashToolDetails` persists the whole `TruncationResult`, so this is
    //     session-format parity; readers use only its counters.
    //   * `structuredContent.output` — the FULL stream (140 000 B here, capped
    //     at `STRUCTURED_OUTPUT_MAX_BYTES`). It is an execution-time channel:
    //     codemode scripts and `tool_result` handlers read the live
    //     `ToolResult`, never a session record. Upstream's persisted
    //     `ToolResultMessage` has no `structuredContent` field at all, so the
    //     session writer drops this copy
    //     (`session_manager::types::session_tool_result`). Do not remove it
    //     from the result itself — programmatic callers need it.
    let structured_content = if !aborted && !timed_out {
        match exit_code {
            Some(code) => {
                let (full_output, truncated) = capture.full_output(STRUCTURED_OUTPUT_MAX_BYTES);
                let wall_time_seconds =
                    (started_at.elapsed().as_millis() as f64 / 100.0).round() / 10.0;
                let mut structured = serde_json::json!({
                    "output": full_output,
                    "truncated": truncated,
                    "exit_code": serde_json::json!(code),
                    "wall_time_seconds": wall_time_seconds,
                });
                if truncated {
                    if let Some(path) = capture.spill_path() {
                        structured["full_output_path"] = serde_json::json!(path);
                    }
                    if let Some(error) = capture.spill_failed_error() {
                        structured["full_output_error"] = serde_json::json!(error);
                    }
                }
                Some(structured)
            }
            None => None,
        }
    } else {
        None
    };
    let apply_structured = |result: &mut crate::agent::tool_batch::ToolResult| {
        if let Some(structured) = structured_content {
            result.structured_content = Some(structured);
        }
    };

    // Upstream `formatOutput`: the empty-output placeholder is
    // "(no output)" on completed runs (exit-code errors included)
    // and empty on abort/timeout (upstream passes "" in the catch
    // branch).
    let empty_text = if aborted || timed_out {
        ""
    } else {
        "(no output)"
    };

    // 截断（tail）+ 全量落盘 footer + details；totalLines/totalBytes 用增量
    // 维护的全量计数覆盖窗口统计（上游 OutputAccumulator.snapshot）。
    let truncation =
        capture.with_full_totals(truncate_tail(&text, limits.max_lines, limits.max_bytes));
    if truncation.truncated {
        // The advertised full-output file must be the complete stream
        // (upstream temp-file semantics), not just the dropped prefix.
        let full_path = capture.spill_if_needed(&text);
        // Upstream `BashToolDetails` = {truncation, fullOutputPath,
        // fullOutputError}: the reason is set only when the output was
        // truncated AND the spill file could not be written
        // (`core/bash-executor.ts:143-158`).
        let mut details = serde_json::Map::new();
        details.insert("truncation".to_owned(), truncation.to_details_json());
        if let Some(path) = &full_path {
            details.insert("fullOutputPath".to_owned(), serde_json::json!(path));
        }
        if let Some(error) = capture.spill_failed_error() {
            details.insert("fullOutputError".to_owned(), serde_json::json!(error));
        }
        let rendered = format_shell_output(
            &truncation,
            full_path.as_deref(),
            capture.spill_failed_error(),
            empty_text,
        );
        return match status_line {
            None => {
                let mut result = ToolResult::ok(rendered);
                result.details = Some(serde_json::Value::Object(details));
                apply_structured(&mut result);
                result
            }
            Some(line) => {
                let mut result = ToolResult::error(append_status(&rendered, &line));
                result.details = Some(serde_json::Value::Object(details));
                apply_structured(&mut result);
                result
            }
        };
    }
    match status_line {
        None => {
            let mut result = ToolResult::ok(if text.is_empty() {
                empty_text.to_owned()
            } else {
                text
            });
            apply_structured(&mut result);
            result
        }
        Some(line) => {
            // Upstream `appendStatus(outputText, status)` does NOT trim the
            // captured output: a command that wrote `out\nerr\n` renders
            // `out\nerr\n\n\nCommand exited with code 7` (the blank line the
            // trailing newline already produced, then appendStatus's own
            // `\n\n`). The old `trim_end()` here collapsed that into
            // `out\nerr\n\nCommand exited with code 7`, so the model saw a
            // different tail than upstream for every non-zero exit. The
            // `(no output)` placeholder still replaces an EMPTY capture
            // (upstream `formatOutput(snapshot, "(no output)")` runs before
            // appendStatus).
            let mut result = ToolResult::error(append_status(
                if text.is_empty() { empty_text } else { &text },
                &line,
            ));
            apply_structured(&mut result);
            result
        }
    }
}

/// Map a pooled [`super::super::shell_pool::ProtocolOutcome`] onto the shared
/// result builder. `None` means the pool could not start the command (the
/// caller falls back to the per-call spawn path); a post-write protocol loss
/// is a terminal error result carrying the captured output, never a replay.
pub(super) fn pooled_tool_result(
    outcome: super::super::shell_pool::ProtocolOutcome,
    started_at: std::time::Instant,
    timeout_secs: Option<f64>,
    timeout_from_setting: bool,
) -> Option<ToolResult> {
    match outcome {
        super::super::shell_pool::ProtocolOutcome::Completed { rc, capture } => {
            let mut guard = capture
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            Some(finalize_shell_result(
                &mut guard,
                started_at,
                Some(rc),
                false,
                false,
                ShellTimeoutReport {
                    secs: timeout_secs,
                    from_setting: timeout_from_setting,
                    ..ShellTimeoutReport::default()
                },
            ))
        }
        super::super::shell_pool::ProtocolOutcome::TimedOut { capture } => {
            let mut guard = capture
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            Some(finalize_shell_result(
                &mut guard,
                started_at,
                None,
                false,
                true,
                ShellTimeoutReport {
                    secs: timeout_secs,
                    from_setting: timeout_from_setting,
                    ..ShellTimeoutReport::default()
                },
            ))
        }
        super::super::shell_pool::ProtocolOutcome::Aborted { capture } => {
            let mut guard = capture
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            Some(finalize_shell_result(
                &mut guard,
                started_at,
                None,
                true,
                false,
                ShellTimeoutReport {
                    secs: timeout_secs,
                    from_setting: timeout_from_setting,
                    ..ShellTimeoutReport::default()
                },
            ))
        }
        // The script was written before the protocol was lost: the command
        // may have run, so report the captured output as a terminated run
        // instead of spawning the same command again.
        super::super::shell_pool::ProtocolOutcome::LostAfterWrite { capture } => {
            let mut guard = capture
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            Some(finalize_shell_result(
                &mut guard,
                started_at,
                None,
                false,
                false,
                ShellTimeoutReport {
                    secs: timeout_secs,
                    from_setting: timeout_from_setting,
                    ..ShellTimeoutReport::default()
                },
            ))
        }
        super::super::shell_pool::ProtocolOutcome::Lost => None,
    }
}
