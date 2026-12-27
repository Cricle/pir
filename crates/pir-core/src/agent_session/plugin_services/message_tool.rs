use super::*;

// ---------------------------------------------------------------------------
// MessageService
// ---------------------------------------------------------------------------

/// Live message injection: a native service call becomes the EXACT JSON
/// payload the JS host function produces and lands in the session's bounded
/// native-action queue. `apply_extension_notifications` drains that queue
/// through `consume_send_message` / `consume_send_user_message` /
/// `consume_append_entry`, so both faces share one persistence path.
pub(super) struct LiveMessageService {
    pub(super) state: Arc<LiveSessionState>,
}

impl LiveMessageService {
    /// Queue one action, then flush on the caller's runtime when there is one.
    ///
    /// Without a current runtime the action simply stays queued: the next run
    /// boundary or idle `apply_extension_notifications` drain applies it.
    /// Never panics and never blocks the calling plugin.
    fn enqueue(&self, kind: NativeActionKind, payload: JsonValue) {
        let Some(session) = self.state.session() else {
            return;
        };
        session.queue_native_action(kind, payload);
        let Ok(runtime) = tokio::runtime::Handle::try_current() else {
            return;
        };
        // Detached by design: the service methods are synchronous and match
        // the JS host functions' fire-and-forget contract.
        drop(runtime.spawn(async move { session.flush_native_actions().await }));
    }
}

impl MessageService for LiveMessageService {
    fn send_message(&self, message: CustomMessage, options: SendMessageOptions) {
        // JS wire shape (`prelude.js.txt` sendMessage):
        // `{message: {customType, content, display, details?}, options:
        // {triggerTurn?, deliverAs?}}`. Optional fields are omitted exactly
        // where `JSON.stringify` drops `undefined`.
        let mut message_json = serde_json::Map::new();
        message_json.insert(
            "customType".to_owned(),
            JsonValue::String(message.custom_type),
        );
        message_json.insert("content".to_owned(), message.content);
        message_json.insert("display".to_owned(), JsonValue::Bool(message.display));
        if let Some(details) = message.details {
            message_json.insert("details".to_owned(), details);
        }
        let mut options_json = serde_json::Map::new();
        if let Some(trigger_turn) = options.trigger_turn {
            options_json.insert("triggerTurn".to_owned(), JsonValue::Bool(trigger_turn));
        }
        if let Some(deliver_as) = options.deliver_as {
            options_json.insert(
                "deliverAs".to_owned(),
                JsonValue::String(deliver_as.as_str().to_owned()),
            );
        }
        self.enqueue(
            NativeActionKind::SendMessage,
            serde_json::json!({
                "message": JsonValue::Object(message_json),
                "options": JsonValue::Object(options_json),
            }),
        );
    }

    fn send_user_message(&self, content: UserContent, options: SendUserMessageOptions) {
        // JS wire shape: `{content: string | block[], options: {deliverAs?}}`.
        let content = match content {
            UserContent::Text(text) => JsonValue::String(text),
            UserContent::Blocks(blocks) => JsonValue::Array(blocks),
        };
        let mut options_json = serde_json::Map::new();
        if let Some(deliver_as) = options.deliver_as {
            options_json.insert(
                "deliverAs".to_owned(),
                JsonValue::String(deliver_as.as_str().to_owned()),
            );
        }
        self.enqueue(
            NativeActionKind::SendUserMessage,
            serde_json::json!({
                "content": content,
                "options": JsonValue::Object(options_json),
            }),
        );
    }

    fn append_entry(&self, custom_type: &str, data: Option<JsonValue>) {
        // JS wire shape: `{customType: String(customType), data: data ?? null}`.
        self.enqueue(
            NativeActionKind::AppendEntry,
            serde_json::json!({
                "customType": custom_type,
                "data": data.unwrap_or(JsonValue::Null),
            }),
        );
    }
}

// ---------------------------------------------------------------------------
// ToolService
// ---------------------------------------------------------------------------

/// Live tool execution, exec, and in-flight updates.
pub(super) struct LiveToolService {
    pub(super) state: Arc<LiveSessionState>,
    /// Monotonic child-call sequence: `<caller_id>/<n>` ids never repeat
    /// within one activation even when a caller reuses its call id.
    pub(super) next_call: AtomicU64,
}

impl ToolService for LiveToolService {
    fn callable_tools(&self) -> Arc<[ToolInfo]> {
        // The merged callable surface (core + registry defs), sharing the
        // per-generation memo with `SessionService::all_tools`.
        self.state.all_tools()
    }

    fn execute_tool(
        &self,
        caller_id: &str,
        name: &str,
        args: JsonValue,
        options: ExecuteToolOptions,
    ) -> ServiceFuture<'static, ServiceResult<NestedToolOutcome>> {
        let state = Arc::clone(&self.state);
        let caller_id = caller_id.to_owned();
        let name = name.to_owned();
        let sequence = self.next_call.fetch_add(1, Ordering::Relaxed);
        Box::pin(async move {
            let session = state.session().ok_or_else(|| {
                PluginServiceError::failed("tool execution requires a live session")
            })?;
            let tool_call_id = format!("{caller_id}/{sequence}");
            let started = Instant::now();
            let host = state.host();
            // The merged registry decides existence (core and plugin tools
            // share one first-name-wins surface) and is the registry the
            // scheduler executes from. An absent name keeps the historical
            // typed failure instead of a synthesized error result.
            let registered = match host.as_ref() {
                Some(host) => session.merged_tool_registry(host).get(&name).is_some(),
                None => state.tools.get(&name).is_some(),
            };
            if !registered {
                return Err(PluginServiceError::failed(format!(
                    "tool `{name}` is not registered by the session"
                )));
            }
            // Run the first call through the SAME scheduler/gate path a
            // model-issued call takes: `tool_call`/`tool_result` hooks in the
            // documented plugin order, the tool's execution mode, the
            // session's per-file mutation queues and `background: true`
            // detach. The executor is session-rooted (no parent call) and its
            // child sequence continues the service's session-wide counter, so
            // `<caller>/<n>` ids stay unique when a caller reuses its id.
            let executor = session.native_service_tool_executor(&caller_id, sequence);
            let outcome = executor
                .execute_with_options(
                    &name,
                    args,
                    crate::agent::nested_tool_calls::ExecuteToolOptions {
                        background: options.background,
                    },
                )
                .await;
            // A service call has no model-issued caller to consume the
            // nested-call record; drop the root scope the executor registered
            // instead of pinning one recorder per caller id for the session's
            // lifetime.
            let _ = executor.shared().take_record(&caller_id);
            let duration_ms = u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX);
            Ok(NestedToolOutcome {
                tool_call_id,
                duration_ms: Some(duration_ms),
                ..outcome
            })
        })
    }

    fn exec(
        &self,
        command: &str,
        args: Vec<String>,
        options: ExecOptions,
    ) -> ServiceFuture<'static, ServiceResult<ExecResult>> {
        let command = command.to_owned();
        let cwd = options.cwd.unwrap_or_else(|| self.state.cwd.to_path_buf());
        let timeout_ms = options.timeout_ms;
        let signal = options.signal;
        Box::pin(
            async move { Ok(run_native_exec(&command, &args, &cwd, timeout_ms, signal).await) },
        )
    }

    fn update(&self, call: &ToolCallRef, partial: JsonValue) {
        // The trait is synchronous; the unified plugin dispatch is async.
        // Schedule it on the caller's runtime without blocking. A dropped
        // session/runtime simply skips the fire-and-forget update.
        let Some(session) = self.state.session() else {
            return;
        };
        let Ok(runtime) = tokio::runtime::Handle::try_current() else {
            return;
        };
        let call = call.clone();
        drop(runtime.spawn(async move {
            session.dispatch_native_tool_update(call, partial).await;
        }));
    }
}

/// Maximum bytes captured per stream for a native `pi.exec` call (the same
/// 1 MiB bound the JS face applies), with a truncation notice.
const MAX_EXEC_OUTPUT_BYTES: usize = 1024 * 1024;

/// Run one direct subprocess for `ToolService::exec`.
///
/// The command is spawned DIRECTLY with its argv (never through a shell — the
/// options carry no shell request), matching the JS `pi.exec` contract. The
/// child's stdin is null, both pipes are drained concurrently with the wait
/// (so output can never block the child), and cwd/timeout/abort are honored:
/// an abort or timeout kills the child and reports `killed: true`. This is
/// the same spawn shape the bash tool's per-call path uses, minus the shell.
async fn run_native_exec(
    command: &str,
    args: &[String],
    cwd: &Path,
    timeout_ms: Option<f64>,
    signal: Option<CancellationHandle>,
) -> ExecResult {
    use std::process::Stdio;

    let mut spawn = tokio::process::Command::new(command);
    spawn
        .args(args)
        .current_dir(cwd)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    // The bash tool's spawn seam: on Unix the child leads its own process
    // group so the tree kill below reaches its descendants; on Windows the
    // tree-kill handle arms the Job/sweep machinery at termination time.
    crate::coding_agent::tools::shell_pool::apply_tree_kill_spawn_attributes(&mut spawn);
    let mut child = match spawn.spawn() {
        Ok(child) => child,
        Err(error) => {
            return ExecResult {
                stdout: String::new(),
                stderr: format!("failed to spawn `{command}`: {error}"),
                code: 1,
                killed: false,
            }
        }
    };
    let pid = child.id();
    let tree_kill = pid.map(|pid| {
        (
            crate::coding_agent::tools::shell_pool::ProcessTreeKill::attach(&child),
            pid,
        )
    });
    let stdout = child.stdout.take();
    let stderr = child.stderr.take();
    // Upstream ignores falsy / non-positive timeouts (`exec.ts:75`).
    let deadline = timeout_ms.filter(|ms| *ms > 0.0).map(|ms| {
        tokio::time::Instant::now() + Duration::from_millis(ms.min(u32::MAX as f64) as u64)
    });
    let stdout_read = async move {
        match stdout {
            Some(pipe) => read_exec_pipe(pipe).await,
            None => String::new(),
        }
    };
    let stderr_read = async move {
        match stderr {
            Some(pipe) => read_exec_pipe(pipe).await,
            None => String::new(),
        }
    };
    let wait = async move {
        let mut killed = false;
        let mut kill_attempts = 0u32;
        let status = loop {
            match child.try_wait() {
                Ok(Some(status)) => break Some(status),
                Ok(None) => {
                    let aborted = signal.as_ref().is_some_and(CancellationHandle::is_aborted);
                    let timed_out =
                        deadline.is_some_and(|deadline| tokio::time::Instant::now() >= deadline);
                    if aborted || timed_out {
                        killed = true;
                        // Reuse the bash tool's tree kill: a direct child
                        // may have spawned descendants that a root-only
                        // `kill` would leave running.
                        if let Some((tree_kill, pid)) = tree_kill.as_ref() {
                            tree_kill.terminate(*pid);
                        }
                        let _ = child.kill().await;
                        kill_attempts += 1;
                        // A child that somehow survives the kill must not keep
                        // this wait spinning forever (5 ms × 200 ≈ 1 s).
                        if kill_attempts > 200 {
                            break child.try_wait().ok().flatten();
                        }
                    }
                    // Same 5 ms poll granularity as the extension `pi.exec`
                    // worker; the wait never blocks an async worker thread.
                    tokio::time::sleep(Duration::from_millis(5)).await;
                }
                Err(_) => break None,
            }
        };
        (status, killed)
    };
    let (stdout, stderr, (status, killed)) = tokio::join!(stdout_read, stderr_read, wait);
    ExecResult {
        stdout,
        stderr,
        // `code ?? 0` for an exited child (signal death reports 0, upstream
        // `exec.ts:97`) and `1` when the wait itself failed.
        code: status.and_then(|status| status.code()).unwrap_or(0),
        killed,
    }
}

/// Drain one exec pipe up to [`MAX_EXEC_OUTPUT_BYTES`], flagging truncation
/// (never silently dropping output, and never stopping early: the reader
/// drains to EOF so the writer cannot block on a full pipe).
async fn read_exec_pipe<R: tokio::io::AsyncRead + Unpin>(mut pipe: R) -> String {
    let mut captured = Vec::new();
    let mut truncated = false;
    let mut buffer = [0u8; 8192];
    loop {
        match pipe.read(&mut buffer).await {
            Ok(0) | Err(_) => break,
            Ok(count) => {
                let room = MAX_EXEC_OUTPUT_BYTES.saturating_sub(captured.len());
                if count > room {
                    captured.extend_from_slice(&buffer[..room]);
                    truncated = true;
                } else {
                    captured.extend_from_slice(&buffer[..count]);
                }
            }
        }
    }
    let mut text = String::from_utf8_lossy(&captured).into_owned();
    if truncated {
        text.push_str("\n[output truncated]");
    }
    text
}

impl AgentSession {
    /// Build the [`NestedShared`] a native [`ToolService`] call executes
    /// through.
    ///
    /// Every field a scheduled call receives is wired from the session's live
    /// state:
    ///
    /// - the merged tool registry (core + plugin tools, first registration
    ///   per name wins);
    /// - the session's scheduler (execution mode, per-file mutation queues,
    ///   background detach sink);
    /// - `signal`: the in-flight run/compaction's abort signal (fired by
    ///   [`AgentSession::abort`], observed by the tool). While the session is
    ///   IDLE a fresh never-aborted signal is used instead: an abort between
    ///   runs is a no-op for the next run, so an idle service call (bash,
    ///   write, edit, ...) must not inherit a previously aborted slot;
    /// - `session_env`: the same model/thinking/tool/background environment
    ///   the agent loop builds for a run, so tools that spawn agent runs
    ///   (`subagent`) see the real session;
    /// - the live partial-result channel (TUI streaming and the plugin
    ///   `tool_execution_update` fan-out);
    /// - the unified plugin host, installed through
    ///   [`NestedShared::configure_plugins`], so nested `tool_call` /
    ///   `tool_result` gates dispatch in the documented plugin order, exactly
    ///   like a model-issued call.
    ///
    /// A service call has no agent-loop event sink, so the
    /// `tool_execution_start`/`end` events it would emit are discarded; the
    /// scheduler/gate path itself is the same.
    fn native_service_tool_shared(&self) -> Arc<NestedShared> {
        let live_tools = match &self.plugins {
            Some(plugins) => self.merged_tool_registry(plugins),
            None => {
                let mut registry = (*self.tools).clone();
                registry.remove_exposure(ToolExposure::Hidden);
                Arc::new(registry)
            }
        };
        // The slot is only replaced by a run/compaction start and is NOT
        // reset when the run ends, so an idle caller must not read it: after
        // an aborted run the stored signal stays aborted and would make every
        // later native service tool (bash/write/edit/...) fail with
        // "Operation aborted". An abort between runs is a no-op; only
        // RUNNING/COMPACTING carry the live cancellation semantics. An idle
        // service call therefore gets a fresh unaborted signal.
        let signal = match self.session_state() {
            SESSION_RUNNING | SESSION_COMPACTING => self
                .signal
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .clone(),
            _ => AbortSignal::new(),
        };
        let on_update = self.tool_update_channel();
        let session_env = Arc::new(ToolSessionEnv {
            live_model: None,
            live_thinking: None,
            provider_registry: Arc::clone(&self.registry),
            model: self.current_model(),
            thinking: self.current_thinking(),
            session_id: self.session_id(),
            session_file: self.session_path(),
            base_tools: Arc::clone(&self.tools),
            // The session facade is headless: no UI host is attached to
            // `ToolSessionEnv` here (the same posture the agent loop takes
            // for this session).
            has_ui: false,
            project_trusted: crate::extensions::project_trust::resolve_project_trust(
                &self.cwd,
                self.agent_dir(),
            ),
            // Same agent-directory identity the agent loop uses: subagent
            // discovery is rooted at `<agent-dir>/agents` for this session.
            user_agents_dir: Some(self.agent_dir().join("agents")),
            agent_dir: Some(self.agent_dir().to_path_buf()),
            credential: self.explicit_tool_credential(),
            on_update: on_update.clone(),
            live_tools: Some(Arc::clone(&live_tools)),
            active_override: Some(Arc::clone(&self.active_tools_override)),
            background: Some(Arc::new(
                crate::agent_session::background::SessionBackgroundControl::new(Arc::clone(
                    &self.background,
                )),
            )
                as Arc<dyn crate::agent::tool_execution::BackgroundControl>),
            read_ledger: Arc::clone(&self.read_ledger),
            performance: self.performance_settings(),
            session: self
                .self_weak
                .read()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .clone(),
        });
        let sink: crate::agent::nested_tool_calls::NestedEventSink =
            Arc::new(|_event| Box::pin(async {}));
        let shared = NestedShared::new(NestedSharedConfig {
            registry: Arc::clone(&live_tools),
            scheduler: self.scheduler.clone(),
            hooks: None,
            extensions: self.extensions.clone(),
            cwd: self.cwd.clone(),
            signal: Some(signal),
            sequential: true,
            sink,
            session_env: Some(Arc::clone(&session_env)),
            callable: None,
        });
        // Install the unified host so nested `tool_call`/`tool_result` gates
        // dispatch in the documented plugin order, exactly like a
        // model-issued call.
        if let Some(plugins) = &self.plugins {
            shared.configure_plugins(Some(Arc::clone(plugins)), None);
        }
        shared
    }

    /// A session-rooted [`NestedToolExecutor`] for one native [`ToolService`]
    /// call.
    ///
    /// The executor is a top-level call (no parent tool): running
    /// [`NestedToolExecutor::execute_with_options`] on it applies the same
    /// scheduler/gate path a model-issued call receives — `tool_call` /
    /// `tool_result` hooks, execution mode, the session's per-file mutation
    /// queue and `background: true` detach. `sequence` seeds the call id
    /// counter with the service's session-wide next value, preserving the
    /// `<caller_id>/<n>` ids the pre-scheduler implementation minted even when
    /// a caller reuses its id.
    fn native_service_tool_executor(&self, caller_id: &str, sequence: u64) -> NestedToolExecutor {
        NestedToolExecutor::root(self.native_service_tool_shared())
            .for_call_with_child_sequence(caller_id, sequence)
    }
}
