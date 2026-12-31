#[allow(unused_imports)] // feature-slim builds may name none of the parent items
use super::*;

#[cfg(feature = "tool-bash")]
impl AgentTool for BashTool {
    fn name(&self) -> &'static str {
        "bash"
    }
    fn description(&self) -> &str {
        // Upstream `bash.ts:295` wording (the DESCRIPTION carries no
        // `prefer $PIR_BIN grep|sed` hint: a measured 20-turn task read files
        // through `sed -n` instead of `read` when that broad hint was present;
        // the narrower repository-search guideline lives in
        // `prompt_guidelines` instead).
        &self.description
    }
    fn prompt_snippet(&self) -> Option<String> {
        Some("Execute bash commands (ls, grep, find, etc.)".to_owned())
    }
    fn prompt_guidelines(&self) -> Vec<String> {
        vec![
            "You can inspect PI_* environment variables for current model and session details."
                .to_owned(),
            // Repository-wide shell searches bypass the ignore rules a plain
            // `grep -r` does not know about: measured, `grep -rn <tok> .` from
            // the repo root walked 166 GB of `target/` for 29 minutes. The
            // bundled CLI honors .gitignore/.ignore (`--no-ignore` opts out),
            // so steering there is the bounded equivalent of `rg`.
            "For content search use the `grep` tool (honors .gitignore); avoid `grep -r`, which walks ignored build directories such as target/."
                .to_owned(),
        ]
    }
    fn execution_mode(&self) -> ToolExecutionMode {
        ToolExecutionMode::Sequential
    }
    fn has_external_side_effects(&self) -> bool {
        true
    }
    /// Async pool warm-up: when bash is in the callable set and the pool is
    /// enabled, start the persistent member in the background so the first
    /// real call skips the ~300 ms process-creation cost. Idempotent with
    /// the lazy get-or-start path; failures are ignored.
    fn prepare_loadout(
        &self,
        loadout: &crate::agent::tool_execution::ToolLoadout,
    ) -> Option<crate::agent::tool_execution::ToolLoadoutChanges> {
        if loadout.callable.iter().any(|tool| tool.name() == "bash") {
            super::super::shell_pool::prewarm(super::super::shell_pool::ShellProtocol::Bash);
        }
        None
    }
    fn parameters(&self) -> Option<serde_json::Value> {
        Some(serde_json::json!({
            "type": "object",
            "properties": {
                "command": { "type": "string", "description": "Shell command to execute" },
                "timeout": { "type": "number", "description": "Timeout in seconds (optional; without it the tools.commandTimeoutMs setting applies, 120 s unless configured, 0 = unlimited)" }
            },
            "required": ["command"]
        }))
    }
    fn output_schema(&self) -> Option<serde_json::Value> {
        Some(shell_output_schema())
    }
    /// Upstream `bash.ts:260`: the bash tool prefers strict JSON-schema
    /// constrained sampling.
    fn constrained_sampling(&self) -> Option<pir_ai_types::ConstrainedSamplingConfig> {
        Some(pir_ai_types::ConstrainedSamplingConfig::JsonSchema {
            strict: pir_ai_types::StrictPreference::Prefer,
        })
    }
    fn run(&self, args: &serde_json::Value, ctx: &ToolContext) -> BoxFuture<'static, ToolResult> {
        let command = args
            .get("command")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_string();
        // Upstream bash.ts: timeout is OPTIONAL (no default), may be
        // fractional, and is capped at 2_147_483 seconds; a non-finite or
        // non-positive value is rejected.
        let call_timeout_secs =
            match validate_timeout_secs(args.get("timeout").and_then(|v| v.as_f64())) {
                Ok(timeout) => timeout,
                Err(error) => return Box::pin(async move { ToolResult::error(error) }),
            };
        let cwd = ctx.cwd.clone();
        let signal = ctx.signal.clone();
        // Session metadata for the PI_* child environment (upstream
        // `resolveSpawnContext`). pir's ToolContext carries the session model
        // and thinking level but no session id/file, so those two variables
        // are only ever cleared here.
        let session_env = ctx.session_env.clone();
        // Shell preferences (settings `shellCommandPrefix` / `shellPath` /
        // `shellPool` / `tools.commandTimeoutMs`), read from the directory this
        // call's session was built with rather than re-resolving
        // `PIR_AGENT_DIR` per command.
        let prefs = crate::config::settings::shell_prefs_in(&ctx.resolve_agent_dir());
        // Effective timeout: the per-call argument wins; otherwise
        // `tools.commandTimeoutMs` applies (120 s unless configured or
        // disabled with 0 — a deliberate deviation from upstream). A detached
        // background call skips the settings default: it was explicitly
        // started to outlive the turn, so only an explicit timeout caps it.
        let setting_timeout = if ctx.background {
            None
        } else {
            prefs.command_timeout()
        };
        let (timeout_secs, timeout_from_setting) =
            resolve_command_timeout(call_timeout_secs, setting_timeout);
        if prefs.restrict_broad_search {
            if let Some(error) = broad_search_violation(&command) {
                return Box::pin(async move { ToolResult::error(error) });
            }
        }
        // The settings `shellCommandPrefix` applies to the command text in both
        // arms (it is shell syntax, executed where the command runs).
        let command = apply_command_prefix(prefs.command_prefix.as_deref(), &command);
        // An explicitly injected backend wins over the process-wide env_client
        // selection (upstream `BashToolOptions.operations`).
        if let Some(operations) = self.operations.clone() {
            let on_update = ctx.update_channel();
            return Box::pin(async move {
                if signal.as_ref().is_some_and(|s| s.is_aborted()) {
                    return ToolResult::error("Command aborted");
                }
                run_with_operations(BashRun {
                    operations,
                    command: &command,
                    cwd: &cwd,
                    timeout_secs,
                    timeout_from_setting,
                    session_env,
                    on_update,
                    signal,
                })
                .await
            });
        }
        // The env indirection layer (`env_client::selection`): checked before
        // the local shell is resolved, so a machine without a local bash can
        // still drive a remote environment. `None` — the default, no override
        // and no `PI_ENV_SSH_HOST` — leaves the local path below byte-identical.
        if let Some(environment) = crate::env_client::configured_remote_env() {
            let on_update = ctx.update_channel();
            return Box::pin(async move {
                if signal.as_ref().is_some_and(|s| s.is_aborted()) {
                    return ToolResult::error("Command aborted");
                }
                run_remote_bash(
                    environment,
                    &command,
                    timeout_secs,
                    timeout_from_setting,
                    session_env.as_deref(),
                    on_update,
                    signal.clone(),
                )
                .await
            });
        }
        let shell = match resolve_shell_config(prefs.shell_path.as_deref()) {
            Ok(shell) => shell,
            Err(error) => return Box::pin(async move { ToolResult::error(error) }),
        };
        // Persistent-shell pool switch (settings `shellPool`, default on).
        let pool_enabled = prefs.pool;
        // Live partial-result channel (upstream tool `onUpdate`).
        let on_update = ctx.update_channel();
        let background = ctx.background;
        Box::pin(async move {
            if signal.as_ref().is_some_and(|s| s.is_aborted()) {
                return ToolResult::error("Command aborted");
            }
            if !cwd.is_dir() {
                return ToolResult::error(format!(
                    "Working directory '{}' does not exist",
                    cwd.display()
                ));
            }

            let started_at = std::time::Instant::now();
            // Pooled fast path: a long-lived persistent bash member runs every
            // command inside an isolating subshell with a sentinel protocol
            // (shell_pool.rs maps the upstream fresh-shell semantics). The
            // fallbacks — pool off, legacy-WSL stdin transport, member spawn
            // or handshake failure, and a script-write failure before the
            // command is dispatched — take the per-call spawn path below.
            // Protocol loss after the write is terminal (captured output, no
            // replay).
            let mut initial_update_emitted = false;
            if pool_enabled && !shell.stdin_transport() && !background {
                if let Some(outcome) = super::super::shell_pool::global()
                    .execute(super::super::shell_pool::PoolCommand {
                        protocol: super::super::shell_pool::ShellProtocol::Bash,
                        program: shell.program(),
                        cwd: &cwd,
                        command: &command,
                        session_env: session_env.as_deref(),
                        keep: 2 * tool_output_max_bytes(),
                        timeout_secs,
                        signal: signal.as_ref(),
                        on_update: on_update.as_ref(),
                    })
                    .await
                {
                    if let Some(result) =
                        pooled_tool_result(outcome, started_at, timeout_secs, timeout_from_setting)
                    {
                        return result;
                    }
                    // The script write failed before the command was
                    // dispatched: fall back WITHOUT re-emitting the initial
                    // update.
                    initial_update_emitted = true;
                }
                // None: pool not usable this call — the per-call path
                // below emits its own initial update.
            }
            // The abort may have fired while the pool attempt waited for its
            // member (up to the 5 s dispatch window) or fell back: a command
            // must never start after the abort.
            if signal.as_ref().is_some_and(|signal| signal.is_aborted()) {
                return ToolResult::error("Command aborted");
            }
            // Spawn target: the resolved shell, or the real MSYS bash when the
            // resolved one is a Git-for-Windows launcher shim
            // ([`shell_spawn_target`]). A shim shell is not an MSYS process, so
            // the abort/timeout tree kill below (which runs the MSYS subtree
            // sweep and the job) could not reach the command's own processes —
            // an aborted per-call command kept its forked descendants running
            // (measured, same shape as the pool member's).
            let (spawn_program, spawn_path) = shell_spawn_target(shell.program());
            let mut spawn = tokio::process::Command::new(&spawn_program);
            if let Some(path) = spawn_path.as_deref() {
                spawn.env("PATH", path);
            }
            spawn
                .args(shell.args())
                .current_dir(&cwd)
                .stdout(std::process::Stdio::piped())
                .stderr(std::process::Stdio::piped())
                .kill_on_drop(true);
            #[cfg(windows)]
            {
                // CREATE_NO_WINDOW (0x08000000): the per-call shell must not
                // flash a console window (upstream `windowsHide: true`).
                spawn.creation_flags(0x0800_0000);
            }
            apply_tree_kill_spawn_attributes(&mut spawn);
            // PI_* session environment (upstream `resolveSpawnContext`).
            apply_session_env_with(
                &mut spawn,
                session_env.as_deref(),
                spawn_path.as_deref(),
                PathDialect::Posix,
            );
            match shell.command_transport() {
                // Legacy WSL bash: the command arrives on stdin.
                ShellCommandTransport::Stdin => {
                    spawn.stdin(std::process::Stdio::piped());
                }
                // Git Bash on Windows: the command rides `PI_BASH_COMMAND` and
                // the `-c` runner evals it (upstream `utils/shell.ts:41-47`).
                // No argv append, so a long command cannot overflow the Win32
                // command line.
                ShellCommandTransport::Env => {
                    spawn.env(PI_BASH_COMMAND, &command);
                    spawn.stdin(std::process::Stdio::null());
                }
                ShellCommandTransport::Argv => {
                    spawn.arg(&command);
                    // Upstream `stdio: [commandFromStdin ? "pipe" : "ignore",
                    // ...]` (bash.ts:116): never inherit the host's stdin — a
                    // host whose stdin is a held-open pipe (RPC mode) makes
                    // Git Bash block at startup until that pipe closes.
                    spawn.stdin(std::process::Stdio::null());
                }
            }
            let mut child = match spawn.spawn() {
                Ok(child) => child,
                Err(e) => return ToolResult::error(format!("Command failed: {e}")),
            };
            // Tree-kill handle: a Job Object on Windows (fallback taskkill
            // /T /F), the child's own process group on Unix (upstream
            // `killProcessTree` fires on abort/timeout). The RAII guard
            // covers the paths that leave this future without reaching the
            // explicit kill below (caller cancellation, panic, an early
            // return).
            let mut tree_kill = TreeKillGuard::arm(&child);
            if shell.command_transport() == ShellCommandTransport::Stdin {
                if let Some(mut stdin) = child.stdin.take() {
                    use tokio::io::AsyncWriteExt;
                    // The command IS the stdin payload on this transport
                    // (`bash -s`, the legacy WSL path). A failed write means
                    // it never ran: a `bash -s` that hits EOF before any
                    // command exits 0 with no output, so ignoring the error
                    // would report a successful empty run for a command that
                    // never executed. Fail the call instead.
                    if let Err(error) = stdin.write_all(command.as_bytes()).await {
                        let _ = child.start_kill();
                        let _ = child.wait().await;
                        return ToolResult::error(format!(
                            "Command failed: could not deliver the command to the shell's stdin: {error}"
                        ));
                    }
                    drop(stdin);
                }
            }

            // Interleaved stdout/stderr capture into a shared bounded buffer.
            let capture = std::sync::Arc::new(std::sync::Mutex::new(ShellCapture::new(
                2 * tool_output_max_bytes(),
            )));
            let Some(stdout) = child.stdout.take() else {
                return ToolResult::error("Command failed: stdout pipe unavailable");
            };
            let Some(stderr) = child.stderr.take() else {
                return ToolResult::error("Command failed: stderr pipe unavailable");
            };
            let cap_out = capture.clone();
            let cap_err = capture.clone();
            let out_task = spawn_pipe_reader(stdout, move |chunk| {
                if let Ok(mut guard) = cap_out.lock() {
                    guard.append(chunk);
                }
            });
            let err_task = spawn_pipe_reader(stderr, move |chunk| {
                if let Ok(mut guard) = cap_err.lock() {
                    guard.append(chunk);
                }
            });

            // Wait for exit / timeout / abort, stream throttled snapshots,
            // kill the descendant tree on timeout/abort, drain detached pipes
            // through the bounded quiet window, and flush the final snapshot.
            let exit = drive_shell_to_exit(
                &mut child,
                &mut tree_kill,
                &capture,
                out_task,
                err_task,
                on_update.as_ref(),
                started_at,
                timeout_secs,
                signal.as_ref(),
                !initial_update_emitted,
            )
            .await;

            let mut guard = capture
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            finalize_shell_result(
                &mut guard,
                started_at,
                exit.exit_code(),
                exit.aborted,
                exit.timed_out,
                ShellTimeoutReport {
                    shell_exit: exit.timeout_shell_exit(),
                    secs: timeout_secs,
                    from_setting: timeout_from_setting,
                },
            )
        })
    }
}
