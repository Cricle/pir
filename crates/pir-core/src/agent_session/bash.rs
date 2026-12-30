use super::*;

use crate::coding_agent::tools::shell_pool::{
    apply_tree_kill_spawn_attributes, shell_spawn_target, ProcessTreeKill,
};
use crate::coding_agent::truncate::{truncate_tail, DEFAULT_MAX_BYTES, DEFAULT_MAX_LINES};

/// One streamed bash-output chunk callback (upstream `executeBash`'s
/// `onChunk`, agent-session.ts:3851-3870).
pub(super) type BashChunkCallback = Box<dyn Fn(&str) + Send + Sync>;

impl AgentSession {
    // ------------------------------------------------------------------
    // Bash execution (upstream executeBash / abortBash)
    // ------------------------------------------------------------------

    /// Run a shell command outside the agent loop (upstream
    /// `session.executeBash`, backing the RPC `bash` command). The result
    /// carries the combined output, exit code, and cancellation/truncation
    /// flags. `abort_bash` cancels a running command. Like upstream, the
    /// result is recorded into the session context
    /// ([`Self::record_bash_result`]).
    pub async fn execute_bash(&self, command: &str) -> BashResult {
        self.execute_bash_with_options(command, false).await
    }

    /// [`Self::execute_bash`] with upstream's execution options
    /// (`executeBash(command, onChunk, { excludeFromContext })`): when
    /// `exclude_from_context` is set, the recorded result stays in the
    /// transcript but never reaches the LLM context (`!!`-style commands).
    pub async fn execute_bash_with_options(
        &self,
        command: &str,
        exclude_from_context: bool,
    ) -> BashResult {
        let generation = self.session_storage_generation();
        self.execute_bash_with_options_at_generation(command, exclude_from_context, generation)
            .await
    }

    /// [`Self::execute_bash_with_options`] for a caller that captured the
    /// storage generation BEFORE it dispatched a (possibly slow) `user_bash`
    /// hook: the result is recorded only while that generation still names
    /// the live transcript, so a switch that happened in between cannot
    /// persist the outgoing command's `<bash-execution>` into the new session.
    pub async fn execute_bash_with_options_at_generation(
        &self,
        command: &str,
        exclude_from_context: bool,
        generation: u64,
    ) -> BashResult {
        self.execute_bash_with_id_at_generation(
            command,
            exclude_from_context,
            None,
            None,
            generation,
        )
        .await
    }

    /// Dispatch the `user_bash` event for a `!`-prefixed command through BOTH
    /// plugin faces: the session's JS runtime handle (when configured) and the
    /// unified plugin host's native Rust plugins, in host list order.
    ///
    /// This is the host seam the TUI and RPC `!` paths use. A native
    /// `user_bash` handler is consulted exactly once: the host's JS adapter is
    /// the only JS entry in the ordered list, so a session that owns both the
    /// handle and the host never runs the JS handlers twice. With neither face
    /// configured the outcome is [`crate::agent_session::UserBashOutcome::Local`]
    /// and the caller executes the command itself.
    pub async fn dispatch_user_bash_event(
        &self,
        command: &str,
        exclude_from_context: bool,
    ) -> crate::agent_session::UserBashOutcome {
        // The `!` path runs on the TUI worker thread. A JS/native `user_bash`
        // handler that never settles must not keep that worker (and the TUI's
        // spinner/steering state) blocked forever; upstream hook timeouts are
        // minutes long, so use a short command-scale bound and fail closed.
        const USER_BASH_DISPATCH_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(10);
        match tokio::time::timeout(
            USER_BASH_DISPATCH_TIMEOUT,
            crate::agent_session::dispatch_user_bash_with_host(
                self.event_extensions(),
                self.plugins.as_deref(),
                command,
                exclude_from_context,
            ),
        )
        .await
        {
            Ok(outcome) => outcome,
            Err(_) => {
                crate::ext_diag!(
                    "[ext] user_bash dispatch timed out after {}s; command not run",
                    USER_BASH_DISPATCH_TIMEOUT.as_secs()
                );
                crate::agent_session::UserBashOutcome::Aborted {
                    errors: vec![crate::extensions::EventError {
                        ext_id: 0,
                        event: "user_bash".to_owned(),
                        error: format!(
                            "user_bash dispatch timed out after {}s",
                            USER_BASH_DISPATCH_TIMEOUT.as_secs()
                        ),
                        timed_out: true,
                    }],
                }
            }
        }
    }

    /// [`Self::execute_bash`] with the full upstream option set
    /// (`executeBash(command, onChunk, { excludeFromContext, id })`,
    /// agent-session.ts:3851-3870): `on_chunk` receives each interleaved
    /// output chunk, and every chunk ALSO emits the
    /// [`SessionEvent::BashExecutionUpdate`] session event carrying `id`
    /// (upstream `_emit({type: "bash_execution_update", id, delta})`,
    /// agent-session.ts:3862) — independent of any `on_chunk` callback.
    pub async fn execute_bash_with_id(
        &self,
        command: &str,
        exclude_from_context: bool,
        id: Option<&str>,
        on_chunk: Option<BashChunkCallback>,
    ) -> BashResult {
        let generation = self.session_storage_generation();
        self.execute_bash_with_id_at_generation(
            command,
            exclude_from_context,
            id,
            on_chunk,
            generation,
        )
        .await
    }

    /// [`Self::execute_bash_with_id`] with an explicit storage generation:
    /// the result is recorded only while `generation` still names the live
    /// transcript (see [`Self::execute_bash_with_options_at_generation`]).
    pub async fn execute_bash_with_id_at_generation(
        &self,
        command: &str,
        exclude_from_context: bool,
        id: Option<&str>,
        on_chunk: Option<BashChunkCallback>,
        generation: u64,
    ) -> BashResult {
        let id = id.map(str::to_owned);
        let events = self.session_events.clone();
        let emit_update = move |delta: &str| {
            emit_session_event_to(
                &events,
                SessionEvent::BashExecutionUpdate {
                    id: id.clone(),
                    delta: delta.to_owned(),
                },
            );
            if let Some(on_chunk) = &on_chunk {
                on_chunk(delta);
            }
        };
        let abort = AbortSignal::new();
        let seq = self.bash_abort_seq.fetch_add(1, Ordering::Relaxed);
        {
            let mut guard = self
                .bash_abort
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            guard.push((seq, abort.clone()));
        }
        // A12: the registration is owned by an RAII guard, so a caller that
        // drops this future mid-command (RPC disconnect, task cancellation)
        // still removes `(seq, signal)` from the abort set instead of leaking
        // it for the lifetime of the session.
        let registration = BashAbortRegistration { session: self, seq };
        let result = run_shell_command(
            command,
            &self.cwd,
            &self.agent_dir,
            Some(abort),
            Some(&emit_update),
        )
        .await;
        drop(registration);
        // A storage swap during the command (a `/new` while a long `!` was
        // running) makes the captured transcript stale: the old session is
        // persisted by whoever switched, and this result must not land in the
        // replacement.
        if self.session_storage_generation_matches(generation) {
            self.record_bash_result_at_generation(
                command,
                &result,
                exclude_from_context,
                generation,
            )
            .await;
        }
        result
    }

    /// Run one user-typed shell command the way a `!` prompt does, for any
    /// host surface (RPC `bash`, phone `bash`): consult the `user_bash`
    /// extension hook first, then run locally (or via the extension's custom
    /// operations) and record the result. Returns the `BashResult` for the
    /// wire, or the extension handler's error text when the hook refused.
    pub async fn run_user_bash_command(
        &self,
        command: &str,
        exclude_from_context: bool,
        id: Option<&str>,
    ) -> Result<BashResult, String> {
        let generation = self.session_storage_generation();
        let outcome = self
            .dispatch_user_bash_event(command, exclude_from_context)
            .await;
        match outcome {
            crate::agent_session::UserBashOutcome::Handled {
                output,
                exit_code,
                cancelled,
                truncated,
                full_output_path,
                full_output_error,
            } => {
                let result = BashResult {
                    output,
                    exit_code: exit_code.map(|code| code as i32),
                    cancelled,
                    truncated,
                    full_output_path,
                    full_output_error,
                };
                self.record_extension_bash_result_at_generation(
                    command,
                    &result,
                    exclude_from_context,
                    generation,
                )
                .await;
                Ok(result)
            }
            crate::agent_session::UserBashOutcome::Operations { operations } => Ok(self
                .execute_user_bash_operations(
                    &operations,
                    command,
                    exclude_from_context,
                    None,
                    generation,
                )
                .await),
            crate::agent_session::UserBashOutcome::Aborted { errors } => Err(errors
                .last()
                .map(|error| error.error.clone())
                .unwrap_or_else(|| "bash command aborted by an extension handler".to_owned())),
            crate::agent_session::UserBashOutcome::Local => Ok(self
                .execute_bash_with_id_at_generation(
                    command,
                    exclude_from_context,
                    id,
                    None,
                    generation,
                )
                .await),
        }
    }

    /// Cancel all running bash commands (upstream `abortBash`, which aborts
    /// every controller in `_bashAbortControllers`).
    pub fn abort_bash(&self) {
        let guard = self
            .bash_abort
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        for (_, signal) in guard.iter() {
            signal.abort();
        }
    }

    /// Record a bash execution result in the session context (upstream
    /// `recordBashResult`, agent-session.ts:2293-2395). pir has no
    /// `bashExecution` agent-message role, so the record uses the closest
    /// existing entry shapes:
    /// - `exclude_from_context == false`: a `custom_message` entry with
    ///   `customType: "bashExecution"`, content = the framed
    ///   `bashExecutionToText` user text (upstream `convertToLlm` renders
    ///   bashExecution messages as user text) and `details` carrying the full
    ///   upstream field set (command/output/exitCode/cancelled/truncated/
    ///   fullOutputPath).
    /// - `exclude_from_context == true`: a NON-context `custom` entry (same
    ///   type tag), so the record stays in the transcript but out of the LLM
    ///   context (upstream `excludeFromContext`).
    ///
    /// While a run is streaming the record is deferred to the end of the run
    /// (upstream `_pendingBashMessages` flushed on settle) so it can never
    /// land between an assistant tool call and its result.
    pub async fn record_bash_result(
        &self,
        command: &str,
        result: &BashResult,
        exclude_from_context: bool,
    ) {
        self.record_bash_result_with_generation(
            command,
            result,
            exclude_from_context,
            self.session_storage_generation(),
        )
        .await;
    }

    async fn record_bash_result_with_generation(
        &self,
        command: &str,
        result: &BashResult,
        exclude_from_context: bool,
        generation: u64,
    ) {
        let details = serde_json::json!({
            "command": command,
            "output": result.output,
            "exitCode": result.exit_code,
            "cancelled": result.cancelled,
            "truncated": result.truncated,
            "fullOutputPath": result.full_output_path,
            "fullOutputError": result.full_output_error,
        });
        if self.is_streaming() || self.is_compacting() {
            // Defer to the end of the run (upstream `_pendingBashMessages`) or
            // of the manual compaction (the same cut-point race: an append
            // between the snapshot and the compaction entry can fall outside
            // the rebuilt context).
            self.pending_bash
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .push(PendingBashRecord {
                    command: command.to_owned(),
                    details,
                    exclude_from_context,
                    // The transcript this record belongs to: a run that is
                    // still streaming when the storage is swapped must not
                    // flush into the replacement.
                    generation,
                });
            return;
        }
        self.append_bash_record(command, &details, exclude_from_context, generation)
            .await;
    }

    /// [`Self::record_bash_result`] guarded by the storage generation the
    /// caller captured when it STARTED the command: returns `false` (nothing
    /// recorded) once a switch replaced the transcript.
    pub async fn record_bash_result_at_generation(
        &self,
        command: &str,
        result: &BashResult,
        exclude_from_context: bool,
        generation: u64,
    ) -> bool {
        if !self.session_storage_generation_matches(generation) {
            return false;
        }
        self.record_bash_result_with_generation(command, result, exclude_from_context, generation)
            .await;
        true
    }

    /// [`Self::record_extension_bash_result`] guarded by the storage
    /// generation captured at command start (see
    /// [`Self::record_bash_result_at_generation`]).
    pub async fn record_extension_bash_result_at_generation(
        &self,
        command: &str,
        result: &BashResult,
        exclude_from_context: bool,
        generation: u64,
    ) -> bool {
        if !self.session_storage_generation_matches(generation) {
            return false;
        }
        self.record_bash_result_with_generation(command, result, exclude_from_context, generation)
            .await;
        true
    }

    /// Record a bash result an extension handled itself (upstream
    /// rpc-mode.ts:577-586: `session.recordBashResult(command.command,
    /// eventResult.result, { excludeFromContext })`).
    ///
    /// The handler's `BashResult` is recorded VERBATIM — its exit code, its
    /// cancellation/truncation flags and its spill path. The earlier version
    /// took a two-field `{output, isError}` and synthesized `exitCode` 1/0,
    /// which recorded a failing extension-owned command as a success and made
    /// `bashExecutionToText` drop the "Command exited with code N" line the
    /// model relies on (PIR-BIN-137).
    pub async fn record_extension_bash_result(
        &self,
        command: &str,
        result: &BashResult,
        exclude_from_context: bool,
    ) {
        self.record_bash_result(command, result, exclude_from_context)
            .await;
    }

    /// Append one bash-execution record to session storage (see
    /// [`Self::record_bash_result`] for the shape rationale).
    async fn append_bash_record(
        &self,
        command: &str,
        details: &JsonValue,
        exclude: bool,
        expected_generation: u64,
    ) {
        let output = details["output"].as_str().unwrap_or_default();
        let exit_code = details["exitCode"].as_i64();
        let cancelled = details["cancelled"].as_bool().unwrap_or(false);
        let truncated = details["truncated"].as_bool().unwrap_or(false);
        let full_output_path = details["fullOutputPath"].as_str();
        let full_output_error = details["fullOutputError"].as_str();
        let timestamp = pir_ai_types::util::now_ms();
        match &self.session {
            Some(session) => {
                let mut session = session.lock().await;
                if !self.session_storage_generation_matches(expected_generation) {
                    return;
                }
                let _ =
                    session.append_bash_execution(crate::session_manager::BashExecutionRecord {
                        command,
                        output,
                        exit_code,
                        cancelled,
                        truncated,
                        full_output_path,
                        full_output_error,
                        exclude_from_context: exclude,
                        timestamp,
                    });
            }
            None => {
                // Ephemeral sessions keep the output only in the transcript,
                // rendered exactly like `convertToLlm` would (upstream
                // `bashExecutionToText`).
                let text = crate::session_manager::types::bash_execution_to_text(
                    command,
                    output,
                    exit_code,
                    cancelled,
                    truncated,
                    full_output_path,
                    full_output_error,
                );
                let mut history = self
                    .history
                    .write()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                Arc::make_mut(&mut *history).push(Message::User(UserMessage {
                    role: UserRole::User,
                    content: vec![ContentBlock::Text(TextContent {
                        text,
                        text_signature: None,
                    })],
                    tools_added: None,
                    tools_removed: None,
                    sections: None,
                    timestamp,
                }));
            }
        }
    }

    /// Flush bash-execution records deferred during a streaming run (upstream
    /// `_flushPendingBashMessages`, called on settle).
    pub(super) async fn flush_pending_bash_records(&self) {
        let pending: Vec<PendingBashRecord> = self
            .pending_bash
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .drain(..)
            .collect();
        // A record queued against a transcript that has since been replaced
        // belongs to the OUTGOING session (already persisted there when the
        // switch settled): appending it here would attribute the command to a
        // session that never ran it. Re-read per record: a swap can land
        // between appends.
        for record in pending {
            if !self.session_storage_generation_matches(record.generation) {
                continue;
            }
            self.append_bash_record(
                &record.command,
                &record.details,
                record.exclude_from_context,
                record.generation,
            )
            .await;
        }
    }
}

/// One bash-execution record deferred while a run is streaming (see
/// [`AgentSession::record_bash_result`]); flushed on settle.
pub(super) struct PendingBashRecord {
    /// The command line, as recorded in the framed user text.
    command: String,
    /// The upstream `details` payload
    /// (command/output/exitCode/cancelled/truncated/fullOutputPath).
    details: JsonValue,
    /// Whether the record stays in the transcript but out of the LLM context.
    exclude_from_context: bool,
    /// The storage generation captured when the record was queued.
    generation: u64,
}

/// Result of one out-of-loop bash execution (upstream `BashResult`, the RPC
/// `bash` response payload).
#[derive(Debug, Clone, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct BashResult {
    /// Combined stdout + stderr output (possibly truncated).
    pub output: String,
    /// Process exit code; `None` when the process was killed by a signal.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub exit_code: Option<i32>,
    /// Whether the command was cancelled via `abort_bash` or an abort signal.
    pub cancelled: bool,
    /// Whether the output was truncated.
    pub truncated: bool,
    /// Path to the temp file holding the full output, when truncation spilled.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub full_output_path: Option<String>,
    /// Why the full-output temp file could not be written, when the output was
    /// truncated and the spill failed (upstream `BashResult.fullOutputError`,
    /// `core/bash-executor.ts:143-158`).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub full_output_error: Option<String>,
}
/// RAII guard around one out-of-loop shell's process-tree kill.
///
/// The explicit abort branch inside [`run_shell_command`] already kills the
/// tree, but a caller can leave the wait loop without reaching it: the
/// `execute_bash` future is cancelled (an RPC request task dropped, a host's
/// `select!` losing its consumer), a chunk callback panics, or an early return
/// skips the kill. `kill_on_drop(true)` only reaches the shell itself — the
/// command's descendants (a forked `sleep`, a started server) would survive
/// the future's drop. The guard arms once at spawn, kills the whole tree from
/// `Drop` while it is still armed, and is disarmed once the run reaches its
/// own teardown (normal exit or explicit abort). Same lifecycle as the bash
/// tool's `TreeKillGuard`; that type is private to `coding_agent::tools`, so
/// this module wraps the crate-visible `ProcessTreeKill` seam instead of
/// widening another module's surface.
///
/// The kill is synchronous by necessity (see [`ProcessTreeKill::terminate`]):
/// the MSYS sweep needs the root's process-table entry, so it must complete
/// before the root is reaped. Drop therefore blocks the dropping thread for
/// the same 150-300 ms the abort path already accepts, and only on the
/// abnormal path.
struct ShellTreeKill {
    /// `Some((kill handle, root pid))` while the tree may still be running.
    armed: Option<(ProcessTreeKill, u32)>,
}

impl ShellTreeKill {
    /// Arm for a freshly spawned child. The pid is captured here because
    /// `Child::id` returns `None` once the child has been reaped.
    fn arm(child: &tokio::process::Child) -> Self {
        let pid = child.id();
        Self {
            armed: pid.map(|pid| (ProcessTreeKill::attach(child), pid)),
        }
    }

    /// Kill the tree now and disarm (the explicit abort path).
    fn terminate(&mut self) {
        if let Some((kill, pid)) = self.armed.take() {
            kill.terminate(pid);
        }
    }

    /// The child reached its own teardown: intentionally backgrounded
    /// descendants keep running (upstream semantics), so the guard must not
    /// fire at scope exit.
    fn disarm(&mut self) {
        self.armed = None;
    }
}

impl Drop for ShellTreeKill {
    fn drop(&mut self) {
        self.terminate();
    }
}

/// Pipe-quiet grace after the out-of-loop shell exits (or the abort kill
/// fired): the coding-agent bash tool's `EXIT_STDIO_GRACE`
/// (`coding_agent::tools::bash::config`, whose module is private to `tools`).
/// Once the shell itself is gone the pipe readers must not be awaited until
/// EOF: a descendant that inherited the stdout/stderr write ends (`python -m
/// http.server &`, a `nohup` daemon) holds them open for its whole lifetime,
/// so a plain read-until-EOF would keep the TUI `!` block / the RPC `bash`
/// request pending until that process exits. The window re-arms on every
/// captured chunk, so a still-writing descendant is drained instead of cut
/// mid-line.
const SHELL_EXIT_STDIO_GRACE: std::time::Duration = std::time::Duration::from_millis(500);

/// Absolute wall-clock cap on the post-exit pipe drain (the bash tool's
/// `EXIT_STDIO_ABSOLUTE_CAP`). The quiet grace re-arms on every chunk, so a
/// chatty descendant that keeps writing would otherwise keep the call alive
/// forever; the cap bounds it and whatever was captured is returned.
const SHELL_EXIT_STDIO_ABSOLUTE_CAP: std::time::Duration = std::time::Duration::from_secs(5);

/// How often the read loop wakes to poll the shell's own exit (and, once it is
/// gone, to re-evaluate the bounded drain). The tool path wakes on the process
/// exit itself; this path owns a plain read select, so it needs a timer — the
/// same 50 ms granularity the bash tool's process polling accepts. It is the
/// only timer in the loop, so it also bounds how long a quiet pipe can park
/// the call after the shell exited.
const SHELL_EXIT_POLL_INTERVAL: std::time::Duration = std::time::Duration::from_millis(50);

/// The note appended when the absolute drain cap (not a quiet pipe) ended the
/// capture. Same vocabulary as the bash tool's timeout line
/// (`format_command_timed_out`): "the shell exited …, but background
/// processes it started kept writing output". Deliberately NOT an error: the
/// shell ran and exited on its own terms; a descendant outliving it is normal
/// `&` semantics, and only the capture is incomplete.
fn background_drain_note(
    exit_code: Option<i32>,
    shell_ran_for: Option<std::time::Duration>,
) -> String {
    let shell = match (exit_code, shell_ran_for) {
        (Some(code), Some(ran)) => format!(
            "The shell exited with code {code} after {:.1} seconds",
            ran.as_secs_f64()
        ),
        (None, Some(ran)) => format!("The shell exited after {:.1} seconds", ran.as_secs_f64()),
        (Some(code), None) => format!("The shell exited with code {code}"),
        (None, None) => "The shell exited".to_owned(),
    };
    format!(
        "{shell}, but background processes it started kept writing output; the captured output stops after {} seconds.",
        SHELL_EXIT_STDIO_ABSOLUTE_CAP.as_secs()
    )
}

/// Wait for the shell child to be reaped while observing the abort signal.
///
/// The caller can reach the teardown with the shell still running — its pipes
/// closed themselves (`exec 1>&- 2>&-; sleep …`) or the pipeline ended — so
/// this wait is the last place `abort_bash` must still be able to cancel the
/// call: the abort kills the tree and the shell, then the reaping wait runs
/// (the root is already being terminated, so it cannot block). Returns the
/// reaped status and whether the run was cancelled.
async fn reap_shell(
    child: &mut tokio::process::Child,
    tree_kill: &mut ShellTreeKill,
    abort: Option<&AbortSignal>,
    cancelled: bool,
    status: Option<std::process::ExitStatus>,
) -> (Option<std::process::ExitStatus>, bool) {
    if status.is_some() {
        return (status, cancelled);
    }
    let mut cancelled = cancelled;
    let mut abort_wait = std::pin::pin!(async {
        match abort {
            Some(signal) => signal.cancelled().await,
            None => std::future::pending::<()>().await,
        }
    });
    // `child.wait()` borrows the child mutably, so the wait is scoped to this
    // block; the abort kill below runs once that borrow is dropped.
    let waited = {
        let wait = child.wait();
        tokio::pin!(wait);
        let mut waited = None;
        tokio::select! {
            // `if !cancelled`: a completed abort future must never be polled
            // again (select! would resume a finished async block and panic).
            _ = &mut abort_wait, if !cancelled => {
                cancelled = true;
            }
            result = &mut wait => waited = Some(result),
        }
        waited
    };
    match waited {
        Some(result) => (result.ok(), cancelled),
        None => {
            tree_kill.terminate();
            let _ = child.start_kill();
            (child.wait().await.ok(), cancelled)
        }
    }
}

/// Run one shell command, capturing interleaved stdout/stderr into a bounded
/// rolling buffer (the same capture/spill policy as the `bash` tool). The
/// optional abort signal cancels the process, mirroring `abort_bash`; the
/// wait races the signal (await-able) against the pipe reads, so `abort_bash`
/// kills the child immediately instead of at the next poll tick. `on_chunk`
/// (upstream `executeBash`'s `onChunk`, agent-session.ts:3858-3862) receives
/// every decoded read chunk as it arrives.
///
/// The spawn uses the shared shell-spawn seam
/// (`coding_agent::tools::shell_pool::{shell_spawn_target, ProcessTreeKill}`),
/// exactly like the bash tool's per-call arm: the resolved program may be a
/// Git-for-Windows launcher shim rather than the real MSYS bash, and a shim
/// shell is not an MSYS process — killing it would leave the command's own
/// processes (`sleep 30 &` style descendants) running. The abort therefore
/// kills the whole TREE (`ProcessTreeKill::terminate`, which runs the MSYS
/// subtree sweep, then `taskkill /T`, then the job) instead of only the root.
pub(crate) async fn run_shell_command(
    command: &str,
    cwd: &Path,
    agent_dir: &Path,
    abort: Option<AbortSignal>,
    on_chunk: Option<&(dyn Fn(&str) + Send + Sync)>,
) -> BashResult {
    if !cwd.is_dir() {
        return BashResult {
            output: format!("Working directory '{}' does not exist", cwd.display()),
            exit_code: None,
            cancelled: false,
            truncated: false,
            full_output_path: None,
            full_output_error: None,
        };
    }
    // Shell resolution + `shellCommandPrefix` (upstream `executeBash`,
    // agent-session.ts:3871-3900: `createLocalBashOperations({ shellPath })`
    // over the settings `getShellPath()` / `getShellCommandPrefix()`). A bare
    // `bash` is not equivalent: on Windows it resolves through PATH, which can
    // land on the `System32\bash.exe` WSL launcher when the PATH order shifts.
    // This is the same resolution the bash tool and the TUI `!` path use, but
    // scoped to THIS session's agent directory (D1): a mid-process
    // `PIR_AGENT_DIR` change must not re-point a live session's settings.
    let prefs = crate::config::settings::shell_prefs_in(agent_dir);
    let command =
        crate::coding_agent::tools::apply_command_prefix(prefs.command_prefix.as_deref(), command);
    let shell = match crate::coding_agent::tools::resolve_shell_config(prefs.shell_path.as_deref())
    {
        Ok(shell) => shell,
        Err(error) => {
            return BashResult {
                output: error,
                exit_code: None,
                cancelled: false,
                truncated: false,
                full_output_path: None,
                full_output_error: None,
            }
        }
    };
    // Spawn target: the resolved shell, or the real MSYS bash when the
    // resolved one is a Git-for-Windows launcher shim (with that spawn's
    // `PATH` fixup). A shim shell is not an MSYS process, so the abort tree
    // kill below could not reach the command's own processes.
    let (spawn_program, spawn_path) = shell_spawn_target(shell.program());
    let mut spawn = tokio::process::Command::new(&spawn_program);
    if let Some(path) = spawn_path {
        spawn.env("PATH", path);
    }
    spawn.args(shell.args());
    if shell.env_transport() {
        // Windows Git Bash: the command travels in `PI_BASH_COMMAND`, the
        // `-c` runner evals it (upstream `utils/shell.ts:41-47`).
        spawn.env(
            crate::coding_agent::tools::PI_BASH_COMMAND,
            command.as_str(),
        );
        spawn.stdin(std::process::Stdio::null());
    } else if shell.stdin_transport() {
        // Legacy WSL bash takes the command on stdin (`-s`).
        spawn.stdin(std::process::Stdio::piped());
    } else {
        spawn.arg(&command);
        // Upstream `stdio: [commandFromStdin ? "pipe" : "ignore", ...]`
        // (tools/bash.ts:116): the shell's stdin must NOT be inherited. A
        // host whose stdin is a held-open pipe (RPC mode reads commands from
        // it) otherwise makes Git Bash block during startup until that pipe
        // closes — the command only runs after the RPC client disconnects.
        spawn.stdin(std::process::Stdio::null());
    }
    spawn
        .current_dir(cwd)
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .kill_on_drop(true);
    // The tree kill relies on the child leading its own process group on Unix
    // (`killpg`); on Windows it arms the job/sweep machinery at termination
    // time, so attaching here is enough for both.
    apply_tree_kill_spawn_attributes(&mut spawn);
    let mut child = match spawn.spawn() {
        Ok(child) => child,
        Err(error) => {
            return BashResult {
                output: format!("Command failed: {error}"),
                exit_code: None,
                cancelled: false,
                truncated: false,
                full_output_path: None,
                full_output_error: None,
            }
        }
    };
    // Tree kill: a Job Object on Windows (fallback taskkill /T /F), the
    // child's own process group on Unix (upstream `killProcessTree` fires on
    // abort/timeout). The RAII guard covers the paths that leave this future
    // without reaching the explicit abort kill below (caller cancellation, a
    // panicking chunk callback, an early return).
    let mut tree_kill = ShellTreeKill::arm(&child);
    if shell.stdin_transport() {
        if let Some(mut stdin) = child.stdin.take() {
            use tokio::io::AsyncWriteExt;
            // The command is the stdin payload on this transport (`bash -s`,
            // the legacy WSL path). A failed write means it never ran; a
            // `bash -s` that hits EOF first exits 0 silently, which must not
            // be reported as a successful empty run.
            if let Err(error) = stdin.write_all(command.as_bytes()).await {
                // `ShellTreeKill`'s `Drop` terminates the tree when this early
                // return leaves the function.
                return BashResult {
                    output: format!(
                        "Command failed: could not deliver the command to the shell's stdin: {error}"
                    ),
                    exit_code: None,
                    cancelled: false,
                    truncated: false,
                    full_output_path: None,
                    full_output_error: None,
                };
            }
            let _ = stdin.shutdown().await;
        }
    }
    // Bounded rolling capture: memory stays at the keep window no matter how
    // chatty the command is; an evicted prefix streams to the spill temp file
    // and `full_output_path` points at the complete output once truncation
    // applies (the coding-agent bash tool's capture/spill contract).
    let mut capture = BashOutputCapture::new();
    if let Some(mut stdout) = child.stdout.take() {
        let mut stderr = child.stderr.take();
        let mut stdout_buf = [0u8; 8192];
        let mut stderr_buf = [0u8; 8192];
        // Incremental UTF-8 decoders: an 8 KiB read can split a multibyte
        // character, and decoding each read independently would turn both
        // halves into U+FFFD (upstream streams through a `TextDecoder`, which
        // holds the incomplete sequence until the next chunk). The `last`
        // flush below emits any holdback; `StreamDecoder` drops a leading BOM
        // exactly like `TextDecoder`.
        let mut stdout_decoder = crate::env_daemon::decode::StreamDecoder::new();
        let mut stderr_decoder = crate::env_daemon::decode::StreamDecoder::new();
        let mut stdout_done = false;
        let mut stderr_done = stderr.is_none();
        let mut cancelled = false;
        // Post-exit drain state (the bash tool's bounded teardown, mirrored
        // from `coding_agent::tools::bash::payloads::drive_shell_to_exit`):
        // `started_at`/`exit_at` time the shell, `last_data_at` is the
        // quiet-window clock, `shell_status` the reaped exit, and `drain_cut`
        // records that the absolute cap (not a quiet pipe) ended the drain
        // while a write end was still open.
        let started_at = std::time::Instant::now();
        let mut exit_at: Option<std::time::Instant> = None;
        let mut last_data_at = started_at;
        let mut shell_status: Option<std::process::ExitStatus> = None;
        let mut drain_cut = false;
        let mut exit_poll = tokio::time::interval(SHELL_EXIT_POLL_INTERVAL);
        exit_poll.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        // Resolves only when the abort signal fires (never with no signal);
        // borrowed by every select iteration so the signal stays alive.
        let mut abort_wait = std::pin::pin!(async {
            if let Some(signal) = abort.as_ref() {
                signal.cancelled().await;
            } else {
                std::future::pending::<()>().await;
            }
        });
        loop {
            if stdout_done && stderr_done {
                break;
            }
            tokio::select! {
                read = read_into(&mut stdout, &mut stdout_buf), if !stdout_done => {
                    match read {
                        Ok(0) | Err(_) => {
                            stdout_done = true;
                            let tail = stdout_decoder.decode(&[], true);
                            if !tail.is_empty() {
                                if let Some(on_chunk) = on_chunk {
                                    on_chunk(&tail);
                                }
                                capture.append(tail.as_bytes());
                            }
                        }
                        Ok(count) => {
                            last_data_at = std::time::Instant::now();
                            let chunk = stdout_decoder.decode(&stdout_buf[..count], false);
                            if !chunk.is_empty() {
                                if let Some(on_chunk) = on_chunk {
                                    on_chunk(&chunk);
                                }
                                capture.append(chunk.as_bytes());
                            }
                        }
                    }
                }
                read = read_into_optional(stderr.as_mut(), &mut stderr_buf), if !stderr_done => {
                    match read {
                        Ok(0) | Err(_) => {
                            stderr_done = true;
                            let tail = stderr_decoder.decode(&[], true);
                            if !tail.is_empty() {
                                if let Some(on_chunk) = on_chunk {
                                    on_chunk(&tail);
                                }
                                capture.append(tail.as_bytes());
                            }
                        }
                        Ok(count) => {
                            last_data_at = std::time::Instant::now();
                            let chunk = stderr_decoder.decode(&stderr_buf[..count], false);
                            if !chunk.is_empty() {
                                if let Some(on_chunk) = on_chunk {
                                    on_chunk(&chunk);
                                }
                                capture.append(chunk.as_bytes());
                            }
                        }
                    }
                }
                // `if !cancelled`: once the abort future has completed it must
                // never be polled again (select! would resume a finished async
                // block and panic with "`async fn` resumed after completion").
                _ = &mut abort_wait, if !cancelled => {
                    cancelled = true;
                    // Kill the whole tree, not just the shell: the command may
                    // have forked descendants (`sleep 30 &`) that a bare
                    // `start_kill` leaves running (measured: the survivor
                    // shape was exactly the forked descendant). `start_kill`
                    // still runs afterwards, covering the root when the tree
                    // kill found nothing.
                    tree_kill.terminate();
                    let _ = child.start_kill();
                    // An abort must UNBLOCK the caller: stop reading now
                    // instead of waiting for every write end to close. A
                    // descendant that escaped the tree kill (a detached
                    // daemon, an MSYS fork the sweep missed) holds the pipes
                    // for its whole lifetime, so a read-until-EOF kept the
                    // call alive after `abort_bash` returned. The captured
                    // output so far is the result; `exit_code` stays `None`
                    // for a cancelled run.
                    break;
                }
                // The loop's only timer: polls the shell's own exit, and,
                // once it is gone, wakes the bounded drain below so a quiet
                // pipe cannot park the select forever on a descendant that
                // holds the write ends open.
                _ = exit_poll.tick() => {
                    if exit_at.is_none() {
                        if let Ok(Some(status)) = child.try_wait() {
                            shell_status = Some(status);
                            exit_at = Some(std::time::Instant::now());
                        }
                    }
                }
            }
            // Bounded teardown (upstream `waitForChildProcess`, the bash tool's
            // `EXIT_STDIO_GRACE`/`EXIT_STDIO_ABSOLUTE_CAP`): once the shell
            // exited, a quiet pipe ends the call after the grace (re-armed on
            // every chunk so a still-writing descendant is drained), and the
            // absolute cap ends it even when a descendant keeps writing. The
            // call never waits for a descendant to release the pipes.
            if let Some(exit_at) = exit_at {
                let now = std::time::Instant::now();
                if now.duration_since(exit_at) >= SHELL_EXIT_STDIO_ABSOLUTE_CAP {
                    drain_cut = !(stdout_done && stderr_done);
                    break;
                }
                if now.duration_since(exit_at.max(last_data_at)) >= SHELL_EXIT_STDIO_GRACE {
                    break;
                }
            }
        }
        let (shell_status, cancelled) = reap_shell(
            &mut child,
            &mut tree_kill,
            abort.as_ref(),
            cancelled,
            shell_status,
        )
        .await;
        let shell_ran_for = exit_at.map(|exit_at| exit_at.duration_since(started_at));
        let (mut output, truncated, full_output_path, full_output_error) = capture.finish();
        // A descendant outliving the shell is normal `&` semantics (upstream
        // kills only on abort/timeout), so the run keeps the shell's own exit
        // code; the note only records that the capture stopped early. It is
        // deliberately NOT reported as a failure.
        if drain_cut {
            let note = background_drain_note(
                shell_status.and_then(|status| status.code()),
                shell_ran_for,
            );
            if output.is_empty() {
                output = note;
            } else {
                output.push_str("\n\n");
                output.push_str(&note);
            }
        }
        // The command reached its own teardown: backgrounded descendants keep
        // running (upstream kills only on abort/timeout), so the guard must
        // not fire at scope exit. An aborted run already killed the tree.
        tree_kill.disarm();
        return BashResult {
            output,
            exit_code: if cancelled {
                None
            } else {
                shell_status.and_then(|status| status.code())
            },
            cancelled,
            truncated,
            full_output_path,
            full_output_error,
        };
    }
    let (shell_status, cancelled) =
        reap_shell(&mut child, &mut tree_kill, abort.as_ref(), false, None).await;
    let (output, truncated, full_output_path, full_output_error) = capture.finish();
    tree_kill.disarm();
    BashResult {
        output,
        exit_code: if cancelled {
            None
        } else {
            shell_status.and_then(|status| status.code())
        },
        cancelled,
        truncated,
        full_output_path,
        full_output_error,
    }
}

/// RAII registration of one in-flight bash command's abort signal (A12).
///
/// [`AgentSession::execute_bash_with_id`] pushes `(seq, signal)` into the
/// session's abort set before awaiting [`run_shell_command`]. Owning the
/// registration through this guard removes that entry in `Drop`, so a future
/// cancelled at any await point (dropped RPC request task, session teardown)
/// cannot leave a stale `(seq, AbortSignal)` behind for the session's
/// lifetime. Taking the registry mutex here also wakes an `abort_bash`
/// caller blocked on it.
struct BashAbortRegistration<'a> {
    session: &'a AgentSession,
    seq: u64,
}

impl Drop for BashAbortRegistration<'_> {
    fn drop(&mut self) {
        let mut guard = self
            .session
            .bash_abort
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        guard.retain(|(seq, _)| *seq != self.seq);
    }
}

/// In-memory window kept while a bash command streams: 2× the truncation cap,
/// matching the coding-agent bash tool's `ShellCapture` window (the buffer is
/// only trimmed once it doubles, so a steady stream moves each retained byte
/// O(1) times instead of memmoving the window on every chunk).
const BASH_OUTPUT_KEEP_BYTES: usize = 2 * DEFAULT_MAX_BYTES;

/// Process-unique sequence for spill temp-file names: combined with a
/// fixed-length random suffix it keeps concurrent runs from colliding and
/// makes pre-planted names unguessable in the shared temp directory.
static BASH_SPILL_FILE_SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// Create a spill temp file under a fresh name
/// `pir-shell-{pid}-{seq}-{uuid-v4}`, opened exclusively (`create_new`, the
/// Rust O_EXCL) so the call fails rather than following a symlink or
/// overwriting a pre-planted file in the shared temp directory. On Unix the
/// file is created with mode 0600 (owner-only, matching the coding-agent bash
/// tool). The error string is the reason a truncated result reports as
/// `full_output_error`.
fn create_bash_spill_file_checked() -> Result<(std::fs::File, std::path::PathBuf), String> {
    let path = std::env::temp_dir().join(format!(
        "pir-shell-{}-{}-{}",
        std::process::id(),
        BASH_SPILL_FILE_SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed),
        uuid::Uuid::new_v4().simple()
    ));
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create_new(true);
    // The mode applies at creation, so the spill never has a window with
    // 0644 permissions.
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let file = options.open(&path).map_err(|error| {
        format!(
            "could not create the full-output file at {}: {error}",
            path.display()
        )
    })?;
    Ok((file, path))
}

/// Move a trim offset back to a UTF-8 character boundary inside `tail` (the
/// retained window is decoded text, so cutting mid-character would leave a
/// leading replacement char). A UTF-8 character has at most three
/// continuation bytes, so the cut moves back at most three bytes. The offset
/// is never decremented below zero: an offset of 0 is already a boundary, and
/// `0usize - 1` would panic in debug and wrap to `usize::MAX` in release
/// (then the caller's `tail[..excess]` slice unwraps out of range). The bash
/// tool's capture carries the same guard.
fn back_to_utf8_boundary(tail: &[u8], excess: usize) -> usize {
    let mut excess = excess;
    let mut backed = 0;
    while excess > 0 && excess < tail.len() && backed < 3 && (tail[excess] & 0xC0) == 0x80 {
        excess -= 1;
        backed += 1;
    }
    excess
}

/// Bounded rolling capture for [`run_shell_command`]'s interleaved
/// stdout/stderr, mirroring the coding-agent bash tool's `ShellCapture`
/// (whose module is private to `coding_agent::tools`): the in-memory tail is
/// capped at [`BASH_OUTPUT_KEEP_BYTES`], every evicted prefix is written to a
/// 0600 spill temp file as the command streams, and a truncated result points
/// `full_output_path` at the complete stream.
struct BashOutputCapture {
    /// Retained tail of the decoded stream (bounded by the keep window).
    tail: Vec<u8>,
    /// Spill file holding every evicted prefix (and, after
    /// [`Self::spill_if_needed`], the retained tail as well).
    spill: Option<(std::fs::File, std::path::PathBuf)>,
    /// Latched spill failure: the file can no longer be the complete stream
    /// and must not be advertised as `full_output_path` (advertising a
    /// truncated file would point the caller at silent output loss). The
    /// REASON rides along as `full_output_error`, which upstream reports when
    /// the output was truncated and the file could not be written
    /// (`BashResult.fullOutputError`, `core/bash-executor.ts:143-158`).
    spill_failed: Option<String>,
    /// The retained `tail` was appended to the spill file, so the file now
    /// holds the complete stream; a later eviction must not re-write the
    /// buffered head.
    tail_flushed: bool,
}

impl BashOutputCapture {
    fn new() -> Self {
        Self {
            tail: Vec::new(),
            spill: None,
            spill_failed: None,
            tail_flushed: false,
        }
    }

    /// Append one decoded read chunk, trimming the window back to the keep
    /// size once it doubled and streaming the evicted prefix to the spill
    /// file.
    fn append(&mut self, chunk: &[u8]) {
        self.tail.extend_from_slice(chunk);
        if self.tail.len() <= BASH_OUTPUT_KEEP_BYTES.saturating_mul(2) {
            return;
        }
        let excess = back_to_utf8_boundary(
            &self.tail,
            self.tail.len() - BASH_OUTPUT_KEEP_BYTES,
        );
        if excess == 0 {
            return;
        }
        if self.tail_flushed {
            // Defensive: the buffered head already went into the file with
            // the tail flush, so writing it again would duplicate it.
            self.latch_spill_failure(
                "the full-output file already holds the flushed tail".to_owned(),
            );
        } else {
            // Latch spill failures: a failed creation is never retried per
            // chunk, and a failed evicted-prefix write (disk full, the file
            // vanishing) marks the spill file incomplete so the result stops
            // advertising it as the full output.
            if self.spill.is_none() && self.spill_failed.is_none() {
                match create_bash_spill_file_checked() {
                    Ok(spill) => self.spill = Some(spill),
                    Err(error) => self.latch_spill_failure(error),
                }
            }
            if let Some((file, _)) = self.spill.as_mut() {
                if let Err(error) = std::io::Write::write_all(file, &self.tail[..excess]) {
                    self.latch_spill_failure(format!(
                        "could not append to the full-output file: {error}"
                    ));
                }
            }
        }
        self.tail.drain(..excess);
    }

    fn tail_string(&self) -> String {
        String::from_utf8_lossy(&self.tail).into_owned()
    }

    /// Ensure the spill file holds the COMPLETE decoded stream, then return
    /// its path (idempotent). With no eviction yet, `full_text` — the whole
    /// captured output — is written; after an eviction the retained tail is
    /// appended exactly once. A latched spill failure (or a fresh failure
    /// here) yields `None`.
    fn spill_if_needed(&mut self, full_text: &str) -> Option<String> {
        if self.spill_failed.is_some() {
            return None;
        }
        if self.spill.is_none() {
            let (mut file, path) = match create_bash_spill_file_checked() {
                Ok(spill) => spill,
                Err(error) => {
                    self.latch_spill_failure(error);
                    return None;
                }
            };
            if let Err(error) = std::io::Write::write_all(&mut file, full_text.as_bytes()) {
                self.latch_spill_failure(format!(
                    "could not write the full output to the temp file: {error}"
                ));
                return None;
            }
            self.spill = Some((file, path));
            self.tail_flushed = true;
        } else if !self.tail_flushed {
            if let Some((file, _)) = self.spill.as_mut() {
                if let Err(error) = std::io::Write::write_all(file, &self.tail) {
                    self.latch_spill_failure(format!(
                        "could not write the full output to the temp file: {error}"
                    ));
                    return None;
                }
            }
            self.tail_flushed = true;
        }
        self.spill
            .as_ref()
            .map(|(_, path)| path.to_string_lossy().into_owned())
    }

    /// Record the FIRST spill failure and its reason; later failures add
    /// nothing (the first one already explains the loss).
    fn latch_spill_failure(&mut self, reason: String) {
        if self.spill_failed.is_none() {
            self.spill_failed = Some(reason);
        }
    }

    /// Final `(output, truncated, full_output_path, full_output_error)` with
    /// the same tail-truncation semantics `truncate_tail` previously applied
    /// to the whole buffer: the window always contains the final
    /// `2 × max_bytes` bytes, so the retained content is byte-identical, and
    /// an evicted prefix always implies truncation. The error is reported only
    /// when truncation happened and the file could not be written (upstream
    /// gates the field on exactly that pair).
    fn finish(&mut self) -> (String, bool, Option<String>, Option<String>) {
        let text = self.tail_string();
        let truncation = truncate_tail(&text, DEFAULT_MAX_LINES, DEFAULT_MAX_BYTES);
        let full_output_path = if truncation.truncated {
            self.spill_if_needed(&text)
        } else {
            None
        };
        let full_output_error = if full_output_path.is_none() {
            self.spill_failed.clone()
        } else {
            None
        };
        (
            truncation.content,
            truncation.truncated,
            full_output_path,
            full_output_error,
        )
    }
}

/// Read one chunk from a process pipe.
async fn read_into<R>(reader: &mut R, buffer: &mut [u8; 8192]) -> std::io::Result<usize>
where
    R: tokio::io::AsyncRead + Unpin,
{
    use tokio::io::AsyncReadExt;
    reader.read(buffer).await
}

/// [`read_into`] for an optional pipe (`Ok(0)` when absent).
async fn read_into_optional<R>(
    reader: Option<&mut R>,
    buffer: &mut [u8; 8192],
) -> std::io::Result<usize>
where
    R: tokio::io::AsyncRead + Unpin,
{
    match reader {
        Some(reader) => read_into(reader, buffer).await,
        None => Ok(0),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{Duration, Instant};

    /// Scratch dir doubling as the command cwd and the session agent dir
    /// (settings resolution reads the agent dir, so an isolated empty dir
    /// keeps a test from picking up the real user's shell settings).
    fn scratch_dir(tag: &str) -> std::path::PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "pir-out-of-loop-bash-{}-{tag}-{}",
            std::process::id(),
            uuid::Uuid::new_v4().simple()
        ));
        std::fs::create_dir_all(&dir).expect("scratch dir");
        dir
    }

    /// Regression (rv-bash-maincli P2): the out-of-loop shell must not wait
    /// for a background descendant that inherited the stdout/stderr write ends.
    /// The shell exits (`echo done`) while the background `sleep` keeps the
    /// pipes open; the call must still return within the bounded drain window,
    /// carrying the captured output and the shell's own exit code.
    /// The UTF-8 boundary back-off must not decrement past 0: a tail window
    /// whose cut lands on continuation bytes at offset 0 (or within the first
    /// three bytes) used to underflow `usize` — a debug panic and, in release,
    /// a `tail[..usize::MAX]` slice panic.
    #[test]
    fn utf8_boundary_backoff_never_underflows() {
        // Offset 0 with continuation bytes: already a boundary, stays 0.
        assert_eq!(back_to_utf8_boundary(&[0x80, 0x80, 0x80], 0), 0);
        // Walk back stops at 0 instead of underflowing.
        assert_eq!(back_to_utf8_boundary(&[0x80, 0x80, 0x80, 0x80], 2), 0);
        // A normal cut walks back over at most three continuation bytes.
        assert_eq!(
            back_to_utf8_boundary(&[b'A', 0x80, 0x80, 0x80, 0x80], 4),
            1
        );
        // A cut already on a character boundary is unchanged.
        assert_eq!(back_to_utf8_boundary(b"hello", 3), 3);
    }

    #[tokio::test]
    async fn returns_after_the_drain_window_when_a_background_descendant_holds_the_pipes() {
        let cwd = scratch_dir("drain");
        let agent_dir = cwd.clone();
        let started = Instant::now();
        let result = tokio::time::timeout(
            Duration::from_secs(15),
            run_shell_command("sleep 20 & echo done", &cwd, &agent_dir, None, None),
        )
        .await
        .expect("the out-of-loop shell hung while a background descendant held the pipes");
        let elapsed = started.elapsed();
        eprintln!("drain-window call returned in {elapsed:?}");
        assert!(
            elapsed < Duration::from_secs(4),
            "the call took {elapsed:?}; it must return within the bounded drain window"
        );
        assert!(
            result.output.contains("done"),
            "captured output: {:?}",
            result.output
        );
        assert!(!result.cancelled);
        assert_eq!(
            result.exit_code,
            Some(0),
            "the shell's own exit code must survive the descendant outliving it"
        );
        assert!(result.full_output_error.is_none());
        let _ = std::fs::remove_dir_all(&cwd);
    }

    /// Regression: `abort_bash` must unblock an in-flight out-of-loop shell
    /// even when no pipe read can observe the kill. The command closes both
    /// inherited pipes itself (`exec 1>&- 2>&-`) and then sleeps, so the read
    /// loop reaches EOF and the call is inside the child reap when the abort
    /// lands.
    #[tokio::test]
    async fn abort_unblocks_a_shell_that_closed_its_pipes_and_keeps_running() {
        let cwd = scratch_dir("abort-closed");
        let agent_dir = cwd.clone();
        let signal = AbortSignal::new();
        let task = {
            let cwd = cwd.clone();
            let agent_dir = agent_dir.clone();
            let signal = signal.clone();
            tokio::spawn(async move {
                run_shell_command(
                    "exec 1>&- 2>&-; sleep 20",
                    &cwd,
                    &agent_dir,
                    Some(signal),
                    None,
                )
                .await
            })
        };
        tokio::time::sleep(Duration::from_millis(700)).await;
        let aborted_at = Instant::now();
        signal.abort();
        let result = tokio::time::timeout(Duration::from_secs(15), task)
            .await
            .expect("abort_bash did not unblock the in-flight out-of-loop shell")
            .expect("join");
        let elapsed = aborted_at.elapsed();
        eprintln!("abort (pipes closed) returned {elapsed:?} after the signal");
        // Generous: the abort path runs the synchronous tree-kill sweep
        // (MSYS walk + taskkill + job), measured at 150-300 ms idle but
        // seconds under load. The pre-fix call never returned at all (the
        // command's own `sleep 20` outlived the 15 s bound).
        assert!(
            elapsed < Duration::from_secs(10),
            "the call took {elapsed:?} to return after the abort"
        );
        assert!(result.cancelled);
        assert_eq!(result.exit_code, None);
        let _ = std::fs::remove_dir_all(&cwd);
    }

    /// Regression: abort must unblock even when a background descendant still
    /// holds the pipe write ends after the tree kill (an MSYS forked `sleep`
    /// has been measured to escape both the MSYS sweep and the job object).
    /// The descendant writes on a cadence so the bounded drain is still in
    /// flight (re-armed on every chunk) when the abort lands — the state in
    /// which the pre-fix loop read forever.
    #[tokio::test]
    async fn abort_unblocks_when_a_background_descendant_holds_the_pipes() {
        let cwd = scratch_dir("abort-descendant");
        let agent_dir = cwd.clone();
        let signal = AbortSignal::new();
        let task = {
            let cwd = cwd.clone();
            let agent_dir = agent_dir.clone();
            let signal = signal.clone();
            tokio::spawn(async move {
                run_shell_command(
                    "while :; do echo tick; sleep 0.2; done & echo started",
                    &cwd,
                    &agent_dir,
                    Some(signal),
                    None,
                )
                .await
            })
        };
        tokio::time::sleep(Duration::from_millis(700)).await;
        let aborted_at = Instant::now();
        signal.abort();
        let result = tokio::time::timeout(Duration::from_secs(15), task)
            .await
            .expect("abort_bash did not unblock a shell whose descendant holds the pipes")
            .expect("join");
        let elapsed = aborted_at.elapsed();
        eprintln!("abort (descendant holds pipes) returned {elapsed:?} after the signal");
        // Generous for the same reason as the test above.
        assert!(
            elapsed < Duration::from_secs(10),
            "the call took {elapsed:?} to return after the abort"
        );
        assert!(result.cancelled);
        assert_eq!(result.exit_code, None);
        let _ = std::fs::remove_dir_all(&cwd);
    }

    /// Regression for the drain cap + honest note: a descendant that keeps
    /// writing output re-arms the quiet window, so the call must still return
    /// within the absolute cap (never wait out the ~20 s writer); when the cap
    /// cuts it, the tool path's "background processes it started kept writing
    /// output" note is appended — and either way the shell's own `0` exit
    /// survives, i.e. the run is NOT turned into a failure.
    ///
    /// The writer is the repo's proven live-writer shape
    /// (`tests/shell_command_timeout.rs::late-writer`): the shell publishes a
    /// marker from the writer and exits only after it exists, because on a
    /// loaded MSYS host a writer that starts after the shell's exit can lose
    /// the race against the quiet grace.
    #[tokio::test]
    async fn chatty_descendant_is_bounded_and_keeps_the_shells_exit_code() {
        let cwd = scratch_dir("drain-cap");
        let agent_dir = cwd.clone();
        let started_file = cwd.join("writer-started");
        let command = format!(
            "(echo tick; : > '{started}'; for i in $(seq 1 400); do echo tick; sleep 0.05; done) & \
             i=0; while [ ! -f '{started}' ] && [ $i -lt 200 ]; do sleep 0.01; i=$((i+1)); done; echo done",
            started = started_file.to_string_lossy().replace('\\', "/")
        );
        let started = Instant::now();
        let result = tokio::time::timeout(
            Duration::from_secs(25),
            run_shell_command(&command, &cwd, &agent_dir, None, None),
        )
        .await
        .expect("the out-of-loop shell never hit the absolute drain cap");
        let elapsed = started.elapsed();
        eprintln!(
            "absolute-cap call returned in {elapsed:?}: exit={:?} cancelled={} output={:?}",
            result.exit_code, result.cancelled, result.output
        );
        assert!(
            elapsed < Duration::from_secs(15),
            "the call took {elapsed:?}; it must never wait for the ~20 s writer"
        );
        assert!(!result.cancelled);
        assert_eq!(
            result.exit_code,
            Some(0),
            "a descendant outliving the shell must not turn the run into a failure"
        );
        if result.output.contains("kept writing output") {
            // The cap cut a writer that was still going: the tail is the
            // captured output plus the tool path's note.
            assert!(
                result.output.contains("the captured output stops after 5 seconds"),
                "captured output: {:?}",
                result.output
            );
        }
        // No note is also correct when the drain ended on the quiet window:
        // a loaded machine can starve the reader past the 500 ms grace while
        // ticks sit in the pipe, and the tool-path policy ends the call there
        // (the serial run exercises the cap + note end to end; see fix.md).
        let _ = std::fs::remove_dir_all(&cwd);
    }
}
