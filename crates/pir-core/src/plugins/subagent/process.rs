//! Optional process-per-task subagent executor.
//!
//! `executor=process` runs one `pir --mode json --no-session` child per task.
//! The child receives the agent body through `--append-system-prompt`, the
//! agent's model/tool allowlist through the CLI, and the task through stdin.
//! Its JSON event stream is parsed back into the same [`SingleResult`] shape
//! the inline executor produces.

#[cfg(windows)]
use std::os::windows::process::CommandExt;
use std::path::PathBuf;
use std::process::Stdio;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Instant;

use serde_json::Value;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};

use super::*;

static PROMPT_SEQ: AtomicU64 = AtomicU64::new(0);
const MAX_PROCESS_LINE_BYTES: usize = 16 * 1024 * 1024;
const MAX_PROCESS_STDERR_BYTES: u64 = 1024 * 1024;
/// Internal marker envs for process-mode children (never secrets in argv).
pub const SUBAGENT_DEPTH_ENV: &str = "PIR_SUBAGENT_DEPTH";
pub const SUBAGENT_API_KEY_ENV: &str = "PIR_SUBAGENT_API_KEY";

pub(super) struct ProcessChildInputs {
    pub env: Arc<ToolSessionEnv>,
    pub agent: AgentConfig,
    pub task: String,
    pub cwd: PathBuf,
    pub step: Option<usize>,
    pub parent_signal: Option<AbortSignal>,
    pub on_task_update: Option<OnTaskUpdate>,
    pub budget: SubagentBudget,
    pub isolation: Isolation,
    pub worktree_merge: WorktreeMerge,
    /// Current child depth computed by the parent (1-based).
    pub child_depth: usize,
    /// Run id and board, so the parent can `send_to_agent` a process worker.
    pub run_id: u64,
    pub activity: Arc<super::activity::SubagentActivity>,
    /// The parent session the child reports back to over stderr.
    pub parent_session: Option<Arc<crate::agent_session::AgentSession>>,
}

pub(super) async fn run_child_process(inputs: ProcessChildInputs) -> SingleResult {
    let ProcessChildInputs {
        env,
        agent,
        task,
        cwd,
        step,
        parent_signal,
        on_task_update,
        budget,
        isolation,
        worktree_merge,
        child_depth,
        run_id,
        activity,
        parent_session,
    } = inputs;

    let worktree = if isolation == Isolation::Worktree {
        match super::worktree::prepare(&cwd, &agent.name).await {
            Ok(lease) => Some(lease),
            Err(error) => return SingleResult::failed(&agent.name, &task, error, step),
        }
    } else {
        None
    };
    if let Some(signal) = &parent_signal {
        if signal.is_aborted() {
            return SingleResult::failed(
                &agent.name,
                &task,
                "Subagent was aborted".to_owned(),
                step,
            );
        }
    }

    let model = match &agent.model {
        Some(spec) => match resolve_model(&env.provider_registry, spec) {
            Some(model) => model,
            None => {
                return SingleResult::failed(
                    &agent.name,
                    &task,
                    format!("Unknown model: \"{spec}\""),
                    step,
                )
            }
        },
        None => env.dispatch_model(),
    };
    let cwd = worktree
        .as_ref()
        .map(|lease| lease.path.clone())
        .unwrap_or(cwd);
    let prompt_file = match write_agent_prompt(&agent.name, &agent.system_prompt) {
        Ok(path) => path,
        Err(error) => {
            return SingleResult::failed(&agent.name, &task, error, step);
        }
    };

    let mut command = tokio::process::Command::new(process_program());
    command
        .arg("rpc")
        .arg("--no-session")
        .arg("--provider")
        .arg(&model.provider)
        .arg("--model")
        .arg(&model.id)
        .arg("--thinking")
        .arg(if agent.model.is_none() {
            env.dispatch_thinking().wire_key()
        } else {
            crate::ai::providers::resolution::DEFAULT_THINKING_LEVEL.wire_key()
        })
        .arg("--append-system-prompt")
        .arg(&prompt_file)
        .current_dir(&cwd)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    match agent.tools.as_ref() {
        // An explicit empty allowlist means "no tools", not "inherit the
        // child's defaults".
        Some(tools) if tools.is_empty() => {
            command.arg("--no-tools");
        }
        Some(tools) => {
            let mut tools = tools.clone();
            // The reverse channel is implicit, like the inline child's
            // `send_to_parent`: a narrowed allowlist must not silently remove
            // the worker's only way to report mid-run.
            if !tools.iter().any(|tool| tool == "send_to_parent") {
                tools.push("send_to_parent".to_owned());
            }
            command.arg("--tools").arg(tools.join(","));
        }
        // No explicit allowlist: the default four-tool loadout would leave the
        // report tool inactive, so add it as a modifier.
        None => {
            command.arg("--tools").arg("+send_to_parent");
        }
    }
    // Do not inherit a parent trust override across the process boundary. The
    // child resolves the project trust for its own cwd, and `--approve` would
    // incorrectly authorize repo-controlled settings/agents there.
    // Pass the parent-computed depth so the child's own `session_depth` starts
    // at the right value instead of resetting to 0 across the process boundary.
    command.env(SUBAGENT_DEPTH_ENV, child_depth.to_string());
    // Reverse-channel markers: the child registers `send_to_parent` and writes
    // marked stderr lines that the parent drain below forwards to its session.
    command.env(super::messaging::PROCESS_REPORT_ENV, "1");
    command.env(super::messaging::PROCESS_RUN_ID_ENV, run_id.to_string());
    // Inherit the parent's explicit credential only for the child's provider
    // (mirrors the inline path in child.rs). Never place the key in argv.
    if let Some(key) = env
        .credential
        .as_ref()
        .and_then(|credential| credential.key_for(&model.provider))
    {
        command.env(SUBAGENT_API_KEY_ENV, key);
    }
    // A worker is its own invocation: the parent's `--check` handoff must not
    // leak across the process boundary and gate the child's work. The same
    // applies to `--plan`: a delegated worker is not a planning session.
    command.env_remove("PIR_CHECK");
    command.env_remove("PIR_START_PLAN");
    #[cfg(unix)]
    {
        command.process_group(0);
    }
    let mut child = match command.spawn() {
        Ok(child) => child,
        Err(error) => {
            let _ = std::fs::remove_file(&prompt_file);
            return SingleResult::failed(
                &agent.name,
                &task,
                format!("Cannot start process worker: {error}"),
                step,
            );
        }
    };
    // Keep stdin open: the first line starts the run, later `steer` /
    // `follow_up` requests are the parent's `send_to_agent` channel. A
    // dedicated writer task owns the pipe so `LiveChild::send` (sync) can
    // enqueue without awaiting.
    let (stdin_tx, mut stdin_rx) = tokio::sync::mpsc::unbounded_channel::<String>();
    let stdin_task = child.stdin.take().map(|mut stdin| {
        tokio::spawn(async move {
            while let Some(line) = stdin_rx.recv().await {
                if stdin.write_all(line.as_bytes()).await.is_err() {
                    break;
                }
                if stdin.write_all(b"\n").await.is_err() {
                    break;
                }
                let _ = stdin.flush().await;
            }
            let _ = stdin.shutdown().await;
        })
    });
    let prompt_request = serde_json::json!({
        "id": "subagent-prompt",
        "type": "prompt",
        "text": task,
    })
    .to_string();
    let Some(stdin) = stdin_task.as_ref().map(|_| stdin_tx.clone()) else {
        let _ = child.start_kill();
        let _ = std::fs::remove_file(&prompt_file);
        return SingleResult::failed(
            &agent.name,
            &task,
            "Process worker stdin is not piped".to_owned(),
            step,
        );
    };
    if stdin.send(prompt_request).is_err() {
        let _ = child.start_kill();
        let _ = std::fs::remove_file(&prompt_file);
        return SingleResult::failed(
            &agent.name,
            &task,
            "Cannot send task to process worker".to_owned(),
            step,
        );
    }
    // Addressable from the moment the run starts: `send_to_agent` writes
    // steer/follow-up requests onto the same stdin.
    activity.bind_process_child(run_id, agent.name.clone(), stdin);
    let stderr = child.stderr.take().map(|stderr| {
        tokio::spawn(async move {
            // Drain the pipe so a chatty child never blocks on a full stderr
            // buffer. Two kinds of line arrive: marked report frames (forwarded
            // to the parent session) and ordinary diagnostics (retained as a
            // tail, because a process's actual error is usually printed last).
            let mut reader = BufReader::new(stderr);
            let mut buf = Vec::new();
            let cap = MAX_PROCESS_STDERR_BYTES as usize;
            let mut kept = String::new();
            loop {
                match read_line_capped(&mut reader, &mut buf, MAX_PROCESS_LINE_BYTES).await {
                    Ok(0) | Err(_) => break,
                    Ok(_) => {}
                }
                let text = String::from_utf8_lossy(&buf);
                let line = text.trim_end_matches(['\r', '\n']);
                if let Some(payload) = line.strip_prefix(super::messaging::PROCESS_REPORT_PREFIX) {
                    if let (Ok(value), Some(parent)) = (
                        serde_json::from_str::<Value>(payload),
                        parent_session.as_deref(),
                    ) {
                        let text = value
                            .get("text")
                            .and_then(Value::as_str)
                            .unwrap_or_default();
                        let run_id = value.get("runId").and_then(Value::as_u64).unwrap_or(0);
                        let tagged = format!("[subagent #{run_id}] {text}");
                        if value.get("kind").and_then(Value::as_str) == Some("followUp") {
                            parent.follow_up(&tagged);
                        } else {
                            parent.steer(&tagged);
                        }
                    }
                    continue;
                }
                kept.push_str(&line);
                kept.push('\n');
                if kept.len() > cap {
                    // Drop the oldest bytes, keeping the most recent `cap`
                    // bytes on a char boundary.
                    let excess = kept.len() - cap;
                    let cut = kept
                        .char_indices()
                        .map(|(index, _)| index)
                        .find(|index| *index >= excess)
                        .unwrap_or(kept.len());
                    kept.drain(..cut);
                }
            }
            kept
        })
    });
    let Some(stdout) = child.stdout.take() else {
        let _ = child.start_kill();
        let _ = std::fs::remove_file(&prompt_file);
        return SingleResult::failed(
            &agent.name,
            &task,
            "Process worker stdout is not piped".to_owned(),
            step,
        );
    };
    let mut reader = BufReader::new(stdout);
    let mut line = Vec::new();
    let mut messages = Vec::new();
    let mut seen_assistant = std::collections::HashSet::new();
    let mut usage = UsageTotals::default();
    let mut model_id = None;
    let mut stop_reason = None;
    let mut error_message = None;
    let mut timed_out = false;
    let mut turn_budget_exceeded = false;
    let mut token_budget_exceeded = false;
    let mut aborted = false;
    // The process itself is budgeted by its wall-clock/turn limits below;
    // worktree preparation already has its own bounded git calls.
    let deadline = budget.wall_clock.map(|limit| Instant::now() + limit);
    let max_turns = u64::try_from(budget.max_turns).unwrap_or(u64::MAX);
    let max_total_tokens = budget.max_total_tokens;
    loop {
        // Scoped so the pinned read future (and its borrow of `line`) is
        // dropped before the buffer is inspected.
        let outcome = {
            let read = read_line_capped(&mut reader, &mut line, MAX_PROCESS_LINE_BYTES);
            tokio::pin!(read);
            tokio::select! {
                result = &mut read => result,
                _ = wait_abort(parent_signal.clone()) => {
                    aborted = true;
                    break;
                }
                _ = wait_deadline(deadline) => {
                    timed_out = true;
                    break;
                }
            }
        };
        let Ok(count) = outcome else {
            error_message = Some("Cannot read process worker output".to_owned());
            break;
        };
        if count == 0 {
            break;
        }
        if line.len() > MAX_PROCESS_LINE_BYTES {
            error_message = Some("Process worker emitted an oversized JSON line".to_owned());
            break;
        }
        let line = String::from_utf8_lossy(&line);
        if let Some((message, update)) = parse_event(&line) {
            if let Some(update) = update {
                if let Some(on_update) = &on_task_update {
                    let mut snapshot = SingleResult::placeholder(&agent.name, &task);
                    snapshot.pending = true;
                    snapshot.executor = "process";
                    snapshot.messages = update;
                    on_update(Arc::new(snapshot));
                }
            }
            for message in message {
                if !accept_message(&mut seen_assistant, &message) {
                    continue;
                }
                if let Message::Assistant(assistant) = &message {
                    usage.turns += 1;
                    usage.input += assistant.usage.input;
                    usage.output += assistant.usage.output;
                    usage.cache_read += assistant.usage.cache_read;
                    usage.cache_write += assistant.usage.cache_write;
                    usage.cost += assistant.usage.cost.total;
                    usage.context_tokens = assistant.usage.total_tokens;
                    if model_id.is_none() && !assistant.model.is_empty() {
                        model_id = Some(assistant.model.clone());
                    }
                    if assistant.stop_reason != StopReason::Pending {
                        stop_reason = Some(assistant.stop_reason.to_string());
                    }
                    if let Some(error) = &assistant.error_message {
                        error_message = Some(error.clone());
                    }
                    if max_turns != u64::MAX && usage.turns >= max_turns {
                        turn_budget_exceeded = true;
                        messages.push(message);
                        break;
                    }
                    let spent_tokens = usage
                        .input
                        .saturating_add(usage.output)
                        .saturating_add(usage.cache_read)
                        .saturating_add(usage.cache_write);
                    if max_total_tokens > 0 && spent_tokens >= max_total_tokens {
                        token_budget_exceeded = true;
                        messages.push(message);
                        break;
                    }
                }
                messages.push(message);
            }
            if turn_budget_exceeded || token_budget_exceeded {
                break;
            }
        }
    }

    let status = if aborted || timed_out || turn_budget_exceeded || token_budget_exceeded {
        kill_process_tree(&mut child).await;
        let _ = child.wait().await;
        None
    } else {
        enum WaitOutcome {
            Exited(std::io::Result<std::process::ExitStatus>),
            Aborted,
            TimedOut,
        }
        // The child can close stdout and then hang (or keep a grandchild
        // alive). Keep the budget/abort contract active while waiting for the
        // exit status too, instead of awaiting `wait()` unconditionally.
        let mut wait = Box::pin(child.wait());
        let mut deadline_wait = Box::pin(wait_deadline(deadline));
        let outcome = tokio::select! {
            result = &mut wait => WaitOutcome::Exited(result),
            _ = wait_abort(parent_signal.clone()) => WaitOutcome::Aborted,
            _ = &mut deadline_wait => WaitOutcome::TimedOut,
        };
        drop(wait);
        drop(deadline_wait);
        match outcome {
            WaitOutcome::Exited(result) => Some(result),
            WaitOutcome::Aborted => {
                aborted = true;
                kill_process_tree(&mut child).await;
                let _ = child.wait().await;
                None
            }
            WaitOutcome::TimedOut => {
                timed_out = true;
                kill_process_tree(&mut child).await;
                let _ = child.wait().await;
                None
            }
        }
    };
    let stderr_text = match stderr {
        // A grandchild can inherit stderr and keep the pipe open after the
        // direct child exits; never let diagnostics block the task result.
        Some(task) => tokio::time::timeout(std::time::Duration::from_secs(2), task)
            .await
            .ok()
            .and_then(Result::ok)
            .unwrap_or_default(),
        None => String::new(),
    };
    let _ = std::fs::remove_file(&prompt_file);
    // The run is over: stop advertising the stdin channel, then let the
    // writer drain and close the pipe.
    activity.unbind_child(run_id);
    drop(stdin_tx);
    if let Some(task) = stdin_task {
        let _ = tokio::time::timeout(std::time::Duration::from_secs(2), task).await;
    }

    let mut result = SingleResult {
        agent: agent.name.clone(),
        agent_source: agent.source.as_str(),
        task: task.clone(),
        messages,
        usage,
        model: model_id,
        stop_reason,
        error_message,
        stderr: None,
        step,
        pending: false,
        worktree: None,
        executor: "process",
    };
    if aborted {
        result.stop_reason = Some("aborted".to_owned());
        result.error_message = Some("Subagent was aborted".to_owned());
    } else if timed_out {
        let limit = budget.wall_clock.unwrap_or_default();
        result.stop_reason = Some("error".to_owned());
        result.error_message = Some(format!(
            "Subagent wall-clock budget exceeded ({} ms): the process worker was killed",
            limit.as_millis()
        ));
    } else if turn_budget_exceeded {
        result.stop_reason = Some("error".to_owned());
        result.error_message = Some(format!(
            "Subagent turn budget exceeded ({} turns): the process worker was killed",
            budget.max_turns
        ));
    } else if token_budget_exceeded {
        result.stop_reason = Some("error".to_owned());
        result.error_message = Some(format!(
            "{} ({} tokens): the process worker was killed",
            super::child::TOKEN_BUDGET_ERROR_PREFIX,
            budget.max_total_tokens
        ));
    } else if result.stop_reason.as_deref() == Some("length") && result.error_message.is_none() {
        result.error_message = Some(super::child::LENGTH_ERROR_MESSAGE.to_owned());
    } else if let Some(Err(error)) = status {
        result.stop_reason = Some("error".to_owned());
        result.error_message = Some(format!("Cannot wait for process worker: {error}"));
    } else if let Some(Ok(status)) = status {
        if !status.success() {
            result.stop_reason = Some("error".to_owned());
            result.error_message = Some(if stderr_text.trim().is_empty() {
                format!("Process worker exited with {status}")
            } else {
                stderr_text.trim().to_owned()
            });
        }
    }
    if result.stop_reason.is_none() {
        result.stop_reason = Some("stop".to_owned());
    }
    if let Some(lease) = worktree {
        let mut merge_result = super::worktree::WorktreeResult::default();
        if is_failed(&result) {
            // Retain the worktree on failure so the worker's partial changes
            // remain inspectable (matches the conflict-retention policy).
            merge_result.cleaned = false;
            let retained = format!(
                "Worktree retained after failed run at {} (branch {})",
                lease.path.display(),
                lease.branch
            );
            result.error_message = Some(match result.error_message.take() {
                Some(existing) => format!("{existing} — {retained}"),
                None => retained,
            });
        } else if worktree_merge == WorktreeMerge::Auto {
            merge_result = lease.merge().await;
            if let Some(error) = &merge_result.error {
                result.stop_reason = Some("error".to_owned());
                result.error_message = Some(error.clone());
                result.stderr = Some(error.clone());
            }
        }
        result.worktree = Some(lease.outcome(&merge_result));
    }
    if let Some(on_update) = &on_task_update {
        on_update(Arc::new(result.clone()));
    }
    result
}

fn process_program() -> PathBuf {
    std::env::var_os("PIR_FOREMAN_PIR")
        .map(PathBuf::from)
        .or_else(|| std::env::current_exe().ok())
        .unwrap_or_else(|| PathBuf::from("pir"))
}

fn write_agent_prompt(agent: &str, body: &str) -> Result<PathBuf, String> {
    let root = crate::coding_agent::context::agent_dir()
        .join("foreman")
        .join("prompts");
    std::fs::create_dir_all(&root)
        .map_err(|error| format!("Cannot create prompt directory: {error}"))?;
    let name = sanitize(agent);
    let path = root.join(format!(
        "{}-{}-{}.md",
        std::process::id(),
        PROMPT_SEQ.fetch_add(1, Ordering::Relaxed),
        name
    ));
    std::fs::write(&path, body)
        .map_err(|error| format!("Cannot write process worker prompt: {error}"))?;
    Ok(path)
}

fn sanitize(value: &str) -> String {
    let mut out = String::new();
    for ch in value.chars().take(32) {
        if ch.is_ascii_alphanumeric() {
            out.push(ch.to_ascii_lowercase());
        } else {
            out.push('-');
        }
    }
    if out.is_empty() {
        "agent".to_owned()
    } else {
        out
    }
}

#[doc(hidden)]
pub fn parse_event_for_test(line: &str) -> Option<Vec<Message>> {
    parse_event(line).map(|(messages, _)| messages)
}

/// The JSON host emits BOTH `message_end` (stream completion) and `turn_end`
/// (turn completion) for the same assistant response. Keep one copy so the
/// process executor neither duplicates messages nor double-counts usage.
fn accept_message(seen: &mut std::collections::HashSet<String>, message: &Message) -> bool {
    let Message::Assistant(assistant) = message else {
        return true;
    };
    let Ok(signature) = serde_json::to_string(assistant) else {
        return true;
    };
    seen.insert(signature)
}

#[doc(hidden)]
pub fn dedupe_events_for_test(lines: &[&str]) -> Vec<Message> {
    let mut seen = std::collections::HashSet::new();
    let mut messages = Vec::new();
    for line in lines {
        let Some((parsed, _)) = parse_event(line) else {
            continue;
        };
        for message in parsed {
            if accept_message(&mut seen, &message) {
                messages.push(message);
            }
        }
    }
    messages
}

fn parse_event(line: &str) -> Option<(Vec<Message>, Option<Vec<Message>>)> {
    let value: Value = serde_json::from_str(line).ok()?;
    let kind = value.get("type").and_then(Value::as_str)?;
    if !matches!(kind, "message_end" | "turn_end") {
        return None;
    }
    let message = value.get("message")?;
    if message.get("role").and_then(Value::as_str) == Some("assistant") {
        let parsed: Message = serde_json::from_value(message.clone()).ok()?;
        return Some((vec![parsed], None));
    }
    None
}

/// Read one newline-delimited line into `buf` while never retaining more than
/// `cap + 1` bytes. The caller rejects an oversized line, so allocating the
/// whole line first (the old `read_line`) let a misbehaving child force an
/// arbitrarily large allocation before the check.
async fn read_line_capped<R: tokio::io::AsyncBufRead + Unpin>(
    reader: &mut R,
    buf: &mut Vec<u8>,
    cap: usize,
) -> std::io::Result<usize> {
    buf.clear();
    let mut read = 0usize;
    loop {
        let available = reader.fill_buf().await?;
        if available.is_empty() {
            return Ok(read);
        }
        let (take, done) = match available.iter().position(|byte| *byte == b'\n') {
            Some(index) => (index + 1, true),
            None => (available.len(), false),
        };
        if buf.len() <= cap {
            let room = cap.saturating_add(1).saturating_sub(buf.len());
            buf.extend_from_slice(&available[..room.min(take)]);
        }
        read += take;
        reader.consume(take);
        if done {
            return Ok(read);
        }
    }
}

async fn wait_abort(signal: Option<AbortSignal>) {
    match signal {
        Some(signal) => signal.cancelled().await,
        None => std::future::pending::<()>().await,
    }
}

async fn wait_deadline(deadline: Option<Instant>) {
    match deadline {
        Some(deadline) => {
            let now = Instant::now();
            if deadline > now {
                tokio::time::sleep(deadline - now).await;
            }
        }
        None => std::future::pending::<()>().await,
    }
}

// Unix process-group kill is the only raw-FFI block in this file; the
// block-level gate (`tests/unsafe_gate.rs`) pins it to this allowlisted file.
#[allow(unsafe_code)]
async fn kill_process_tree(child: &mut tokio::process::Child) {
    if let Some(pid) = child.id() {
        #[cfg(windows)]
        {
            let system_root = std::env::var_os("SystemRoot")
                .filter(|value| !value.is_empty())
                .unwrap_or_else(|| std::ffi::OsString::from(r"C:\Windows"));
            let _ = tokio::task::spawn_blocking(move || {
                let _ = std::process::Command::new(
                    std::path::Path::new(&system_root)
                        .join("System32")
                        .join("taskkill.exe"),
                )
                .args(["/PID", &pid.to_string(), "/T", "/F"])
                .env("NoDefaultCurrentDirectoryInExePath", "1")
                .creation_flags(0x0800_0000)
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .status();
            })
            .await;
        }
        #[cfg(unix)]
        {
            if let Ok(pid) = libc::pid_t::try_from(pid) {
                // SAFETY: kill only acts on the pid/pgid; the child was
                // spawned with process_group(0), so -pid is its group.
                unsafe {
                    let _ = libc::kill(-pid, libc::SIGKILL);
                }
            }
        }
        #[cfg(not(any(windows, unix)))]
        {
            let _ = pid;
        }
    }
    let _ = child.start_kill();
}
