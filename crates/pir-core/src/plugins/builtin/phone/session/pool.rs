use super::*;

pub(super) const CLOSE_GRACE_MARGIN_MS: u64 = 500;

/// One child event, already shaped as a phone envelope. `event` is a
/// `{"channel":...}` object (rpc/server), so it can be fed straight into
/// [`SessionBridge::dispatch_host_event`].
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SessionEvent {
    pub session_id: String,
    pub event: Value,
}

impl SessionEvent {
    /// Consume the wrapper and return the bridge-ready envelope.
    pub fn into_value(self) -> Value {
        self.event
    }
}

/// Pool tuning and the injectable child command. Every field is a hard bound
/// somewhere: queues, line length, caches, or lifetime.
#[derive(Debug, Clone)]
pub struct PoolConfig {
    /// Working directory for spawned children.
    pub cwd: PathBuf,
    /// Child binary. Defaults to the running `pir` image so a single-binary
    /// deployment works. `#[doc(hidden)]`: tests inject the test binary.
    #[doc(hidden)]
    pub executable: PathBuf,
    /// Child arguments before `--session`. Default `["--mode", "rpc"]`.
    /// `#[doc(hidden)]`: tests inject a mock child entry point.
    #[doc(hidden)]
    pub args: Vec<String>,
    /// Extra environment variables after `PI_PHONE_CHILD=1`.
    #[doc(hidden)]
    pub env: Vec<(String, String)>,
    /// Maximum live sessions. The JS pool is uncapped; this safety cap keeps
    /// the bridge/event queues bounded.
    pub max_sessions: usize,
    /// Maximum bytes of one stdout line (longer lines are reported and
    /// discarded, never buffered without bound).
    pub max_line_bytes: usize,
    /// Trailing messages retained per session for snapshots.
    pub max_cached_messages: usize,
    /// Live tool entries retained per session.
    pub max_live_tools: usize,
    /// Characters kept from one tool text part before it is forwarded.
    pub tool_text_cap_chars: usize,
    /// `SessionEvent` queue size (the server lane's receiver).
    pub event_queue_capacity: usize,
    /// Outbound JSON-line queue per child (stdin writer backpressure).
    pub write_queue_capacity: usize,
    /// Per-request response timeout.
    pub request_timeout: Duration,
    /// How long a restart waits for the new child to appear.
    pub start_timeout: Duration,
    /// How long `stop` waits after the kill signal.
    pub kill_grace: Duration,
    /// Auto-restart delay after an unexpected exit.
    pub restart_delay: Duration,
    /// Restart after an unexpected child exit while the session is alive.
    /// [`SessionPool::set_auto_restart`] can flip this at runtime (for example
    /// only while a phone client is attached).
    pub auto_restart: bool,
    /// Maximum consecutive auto-restarts before the session stays down and
    /// reports an `agent-exit`.
    pub max_restarts: u32,
    /// Upper bound for the exponential restart backoff.
    pub restart_backoff_max: Duration,
    /// A child that stayed alive at least this long resets the restart budget.
    pub restart_budget_reset: Duration,
}

impl PoolConfig {
    pub fn new(cwd: impl Into<PathBuf>) -> Self {
        Self {
            cwd: cwd.into(),
            // An empty path makes `spawn_child` fail instead of falling back to
            // a bare `pir` name, which the Windows search path could resolve to
            // an attacker-controlled binary.
            executable: std::env::current_exe().unwrap_or_default(),
            args: vec!["--mode".to_owned(), "rpc".to_owned()],
            env: Vec::new(),
            max_sessions: 16,
            max_line_bytes: 1024 * 1024,
            max_cached_messages: 4000,
            max_live_tools: 64,
            tool_text_cap_chars: TOOL_TEXT_CAP_CHARS,
            event_queue_capacity: 1024,
            write_queue_capacity: 64,
            request_timeout: Duration::from_millis(REQUEST_TIMEOUT_MS),
            start_timeout: Duration::from_secs(5),
            kill_grace: Duration::from_millis(CHILD_KILL_GRACE_MS),
            restart_delay: Duration::from_millis(CHILD_RESTART_DELAY_MS),
            auto_restart: true,
            max_restarts: DEFAULT_MAX_RESTARTS,
            restart_backoff_max: Duration::from_secs(30),
            restart_budget_reset: Duration::from_secs(60),
        }
    }
}

impl Default for PoolConfig {
    fn default() -> Self {
        Self::new(std::env::current_dir().unwrap_or_else(|_| PathBuf::from(".")))
    }
}

/// Per-session (never global) pool failure. The JS pool throws; this port keeps
/// the failure attached to the session and reports it in
/// [`SessionSummary::last_error`] as well.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PoolError {
    Disposed,
    TooManySessions { max: usize },
    UnknownSession(String),
    NotRunning(String),
    Spawn(String),
    Io(String),
    Timeout { command: String, timeout_ms: u64 },
    ChildError(String),
}

impl std::fmt::Display for PoolError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Disposed => write!(formatter, "phone session pool is disposed"),
            Self::TooManySessions { max } => {
                write!(formatter, "parallel session limit reached ({max})")
            }
            Self::UnknownSession(id) => write!(formatter, "unknown phone session: {id}"),
            Self::NotRunning(id) => write!(formatter, "pi rpc child is not running: {id}"),
            Self::Spawn(error) => write!(formatter, "failed to spawn pi rpc child: {error}"),
            Self::Io(error) => write!(formatter, "pi rpc child I/O error: {error}"),
            Self::Timeout {
                command,
                timeout_ms,
            } => write!(
                formatter,
                "timed out after {timeout_ms}ms waiting for child response to {command}"
            ),
            Self::ChildError(error) => write!(formatter, "{error}"),
        }
    }
}

impl std::error::Error for PoolError {}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SessionModel {
    pub id: String,
    pub name: Option<String>,
    pub provider: String,
}

/// Catalog row, matching the JS `SessionSummary` shape. `kind` is `"parallel"`
/// for pool children; the server lane adds the parent row.
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SessionSummary {
    pub id: String,
    pub kind: &'static str,
    pub session_id: Option<String>,
    pub session_file: Option<String>,
    pub session_name: Option<String>,
    pub label: String,
    pub secondary_label: String,
    pub first_user_preview: Option<String>,
    pub last_user_preview: Option<String>,
    pub model: Option<SessionModel>,
    pub is_running: bool,
    pub is_streaming: bool,
    pub is_compacting: bool,
    pub message_count: u64,
    pub pending_message_count: u64,
    pub has_pending_ui_request: bool,
    /// Compact view of the pending dialog (`id`, `method`, `title`, ...), when
    /// the pool child or live session has one waiting for an answer.
    pub pending_ui_request: Option<Value>,
    pub last_error: String,
    pub last_activity_at: i64,
    pub child_pid: Option<u32>,
    pub cwd: String,
}

#[derive(Debug, Clone, Copy)]
pub(super) struct StopSignal {
    restart: bool,
    quiet: bool,
    immediate: bool,
}

impl StopSignal {
    fn stop() -> Self {
        Self {
            restart: false,
            quiet: true,
            immediate: true,
        }
    }

    fn reload() -> Self {
        Self {
            restart: true,
            quiet: true,
            immediate: true,
        }
    }
}

#[derive(Default)]
pub(super) struct CachedSession {
    last_state: Value,
    messages: Vec<Value>,
    commands: Vec<Value>,
    live_assistant: Option<Value>,
    live_tools: BTreeMap<String, Value>,
    pending_ui: Option<Value>,
    first_user_preview: Option<String>,
    last_user_preview: Option<String>,
    pending_queue_count: u64,
}

pub(super) struct SessionHandle {
    id: String,
    cwd: PathBuf,
    config: Arc<PoolConfig>,
    events_tx: mpsc::Sender<SessionEvent>,
    pool_disposed: Arc<AtomicBool>,
    /// Back-reference so a supervisor that finally exits can remove its own
    /// row and release the session slot (`None` once the pool is gone).
    pool: Weak<PoolInner>,
    /// Runtime switch shared with [`SessionPool::set_auto_restart`].
    auto_restart: Arc<AtomicBool>,
    cache: Mutex<CachedSession>,
    last_error: Mutex<String>,
    running: AtomicBool,
    disposed: AtomicBool,
    child_pid: AtomicU32,
    generation: AtomicU64,
    last_activity_ms: AtomicI64,
    request_counter: AtomicU64,
    pending: Mutex<HashMap<String, oneshot::Sender<Result<Value, String>>>>,
    out_tx: Mutex<Option<mpsc::Sender<String>>>,
    kill_tx: mpsc::Sender<StopSignal>,
    supervisor: Mutex<Option<tokio::task::JoinHandle<()>>>,
    dropped_events: AtomicU64,
}

impl SessionHandle {
    fn new(
        id: String,
        cwd: PathBuf,
        config: Arc<PoolConfig>,
        events_tx: mpsc::Sender<SessionEvent>,
        pool_disposed: Arc<AtomicBool>,
        pool: Weak<PoolInner>,
        auto_restart: Arc<AtomicBool>,
    ) -> (Arc<Self>, mpsc::Receiver<StopSignal>) {
        let (kill_tx, kill_rx) = mpsc::channel(4);
        let handle = Arc::new(Self {
            id,
            cwd,
            config,
            events_tx,
            pool_disposed,
            pool,
            auto_restart,
            cache: Mutex::new(CachedSession::default()),
            last_error: Mutex::new(String::new()),
            running: AtomicBool::new(false),
            disposed: AtomicBool::new(false),
            child_pid: AtomicU32::new(0),
            generation: AtomicU64::new(0),
            last_activity_ms: AtomicI64::new(now_ms()),
            request_counter: AtomicU64::new(0),
            pending: Mutex::new(HashMap::new()),
            out_tx: Mutex::new(None),
            kill_tx,
            supervisor: Mutex::new(None),
            dropped_events: AtomicU64::new(0),
        });
        (handle, kill_rx)
    }

    fn touch(&self) {
        self.last_activity_ms.store(now_ms(), Ordering::Relaxed);
    }

    fn set_error(&self, message: impl Into<String>) {
        *self
            .last_error
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = message.into();
        self.touch();
    }

    fn error(&self) -> String {
        self.last_error
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
    }

    fn emit(&self, event: Value) {
        self.touch();
        let event = SessionEvent {
            session_id: self.id.clone(),
            event,
        };
        match self.events_tx.try_send(event) {
            Ok(()) => {}
            Err(mpsc::error::TrySendError::Full(_)) => {
                self.dropped_events.fetch_add(1, Ordering::Relaxed);
            }
            Err(mpsc::error::TrySendError::Closed(_)) => {}
        }
    }

    fn emit_rpc(&self, payload: Value) {
        self.emit(json!({
            "channel": "rpc",
            "sessionWorkerId": self.id,
            "payload": payload,
        }));
    }

    fn on_spawned(&self, pid: u32) {
        self.running.store(true, Ordering::Release);
        self.child_pid.store(pid, Ordering::Relaxed);
        self.generation.fetch_add(1, Ordering::SeqCst);
        *self
            .last_error
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = String::new();
        self.touch();
    }

    fn reject_pending(&self, message: &str) {
        let pending = std::mem::take(
            &mut *self
                .pending
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner),
        );
        for (_, sender) in pending {
            let _ = sender.send(Err(message.to_owned()));
        }
    }

    fn start_supervisor(
        self: &Arc<Self>,
        child: Child,
        kill_rx: mpsc::Receiver<StopSignal>,
        out_rx: mpsc::Receiver<String>,
    ) {
        let handle = self.clone();
        let join = tokio::spawn(async move {
            handle.supervise(child, kill_rx, out_rx).await;
        });
        *self
            .supervisor
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(join);
    }

    async fn supervise(
        self: Arc<Self>,
        mut child: Child,
        mut kill_rx: mpsc::Receiver<StopSignal>,
        mut out_rx: mpsc::Receiver<String>,
    ) {
        let mut restart_attempts: u32 = 0;
        loop {
            let pid = child.id().unwrap_or(0);
            self.on_spawned(pid);
            let started_at = tokio::time::Instant::now();

            let stdin = child.stdin.take();
            let stdout = child.stdout.take();
            let stderr = child.stderr.take();
            if let Some(stdout) = stdout {
                self.spawn_stdout_reader(stdout);
            }
            if let Some(stderr) = stderr {
                self.spawn_stderr_reader(stderr);
            }

            let mut stdin = stdin;
            let mut signal: Option<StopSignal> = None;
            let status = loop {
                tokio::select! {
                    line = out_rx.recv() => {
                        match line {
                            Some(line) => {
                                if let Some(pipe) = stdin.as_mut() {
                                    if pipe.write_all(line.as_bytes()).await.is_err()
                                        || pipe.write_all(b"\n").await.is_err()
                                        || pipe.flush().await.is_err()
                                    {
                                        // Broken pipe: fall through and wait for exit.
                                    }
                                }
                            }
                            None => {
                                signal = Some(StopSignal::stop());
                                kill_tree_and_child(&mut child, pid).await;
                                break child.wait().await;
                            }
                        }
                    }
                    status = child.wait() => break status,
                    incoming = kill_rx.recv() => {
                        signal = Some(incoming.unwrap_or_else(StopSignal::stop));
                        kill_tree_and_child(&mut child, pid).await;
                        break child.wait().await;
                    }
                }
            };

            *self
                .out_tx
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner) = None;
            self.running.store(false, Ordering::Release);
            self.child_pid.store(0, Ordering::Relaxed);

            let signal_quiet = signal.map(|signal| signal.quiet).unwrap_or(false);
            let explicit_restart = signal.map(|signal| signal.restart).unwrap_or(false);
            let auto_restart_allowed = signal.is_none()
                && !signal_quiet
                && self.auto_restart.load(Ordering::Acquire)
                && !self.disposed.load(Ordering::Acquire)
                && !self.pool_disposed.load(Ordering::Acquire);
            // A child that stayed alive past `restart_budget_reset` is not part
            // of a crash loop: its old crash streak must be cleared BEFORE the
            // budget check, or a session that crashed once, recovered for
            // hours, and crashed again would stay down as if it had exhausted
            // its budget. (The reset used to run only when a restart had
            // already been decided, which is exactly the case the exhausted
            // budget skips.)
            if started_at.elapsed() >= self.config.restart_budget_reset {
                restart_attempts = 0;
            }
            // A crash loop must not run forever: after `max_restarts`
            // consecutive restarts the session stays down and reports it.
            let budget_exhausted =
                auto_restart_allowed && restart_attempts >= self.config.max_restarts;
            let auto_restart = auto_restart_allowed && !budget_exhausted;
            let restarting = explicit_restart || auto_restart;

            let code = status.as_ref().ok().and_then(|status| status.code());
            let mut message = match code {
                Some(code) => format!("pi rpc exited with code {code}"),
                None => "pi rpc exited".to_owned(),
            };
            if budget_exhausted {
                message = format!(
                    "{message}; restart budget exhausted after {} restart(s); staying down",
                    restart_attempts
                );
            }
            self.on_child_exit(&message, code, signal_quiet, restarting);

            if !restarting {
                break;
            }

            let immediate = signal.map(|signal| signal.immediate).unwrap_or(false);
            if auto_restart {
                restart_attempts = restart_attempts.saturating_add(1);
            }
            if !immediate {
                let delay = if auto_restart {
                    restart_delay(&self.config, restart_attempts)
                } else {
                    self.config.restart_delay
                };
                let mut cancelled = false;
                tokio::select! {
                    _ = tokio::time::sleep(delay) => {}
                    incoming = kill_rx.recv() => {
                        // An explicit reload restarts immediately; a stop
                        // (including one during the backoff) cancels it.
                        match incoming {
                            Some(signal) if signal.restart => {}
                            _ => cancelled = true,
                        }
                    }
                }
                if cancelled {
                    break;
                }
            }
            if self.disposed.load(Ordering::Acquire) || self.pool_disposed.load(Ordering::Acquire) {
                break;
            }

            let session_file = self.session_file();
            match spawn_child(&self.config, &self.cwd, session_file.as_deref()) {
                Ok(next) => {
                    let (tx, rx) = mpsc::channel(self.config.write_queue_capacity.max(1));
                    *self
                        .out_tx
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(tx);
                    out_rx = rx;
                    child = next;
                }
                Err(error) => {
                    let message = format!("pi rpc restart failed: {error}");
                    self.set_error(message.clone());
                    self.emit(server_envelope(
                        "agent-exit",
                        json!({
                            "code": Value::Null,
                            "signal": Value::Null,
                            "message": message,
                        }),
                    ));
                    break;
                }
            }
        }

        self.running.store(false, Ordering::Release);
        self.child_pid.store(0, Ordering::Relaxed);
        *self
            .out_tx
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = None;
        self.clear_live_cache();
        // The supervisor is the last owner of a non-restarting session: drop
        // its catalog row and release the slot so a dead session can never
        // consume the pool cap.
        if let Some(pool) = self.pool.upgrade() {
            pool.finalize_session(&self.id);
        }
    }

    fn clear_live_cache(&self) {
        let mut cache = self
            .cache
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        cache.live_assistant = None;
        cache.live_tools.clear();
        cache.pending_ui = None;
        if let Some(state) = cache.last_state.as_object_mut() {
            state.insert("isStreaming".to_owned(), Value::Bool(false));
        }
    }

    fn on_child_exit(&self, message: &str, code: Option<i32>, quiet: bool, restarting: bool) {
        self.clear_live_cache();

        let pending_error = if restarting {
            "Pi rpc is reloading.".to_owned()
        } else if quiet {
            "pi phone session stopped".to_owned()
        } else {
            message.to_owned()
        };
        self.reject_pending(&pending_error);

        if !quiet {
            self.set_error(message.to_owned());
            self.emit(server_envelope(
                "agent-exit",
                json!({
                    "code": code,
                    "signal": Value::Null,
                    "message": message,
                }),
            ));
        }
        self.touch();
    }

    fn spawn_stdout_reader(self: &Arc<Self>, stdout: tokio::process::ChildStdout) {
        let handle = self.clone();
        tokio::spawn(async move {
            let mut reader = BufReader::new(stdout);
            let mut buffer = Vec::new();
            loop {
                match read_bounded_line(&mut reader, &mut buffer, handle.config.max_line_bytes)
                    .await
                {
                    Ok(Some(false)) => {
                        let line = String::from_utf8_lossy(&buffer).into_owned();
                        if !line.is_empty() {
                            handle.handle_line(&line);
                        }
                    }
                    Ok(Some(true)) => {
                        let preview = String::from_utf8_lossy(&buffer);
                        let preview: String = preview.chars().take(200).collect();
                        handle
                            .handle_parse_error(&preview, "child rpc line exceeded max_line_bytes");
                    }
                    Ok(None) => break,
                    Err(error) => {
                        handle.set_error(format!("child stdout read failed: {error}"));
                        break;
                    }
                }
            }
        });
    }

    fn spawn_stderr_reader(self: &Arc<Self>, stderr: tokio::process::ChildStderr) {
        let handle = self.clone();
        tokio::spawn(async move {
            let mut stderr = stderr;
            let mut buffer = [0_u8; 4096];
            loop {
                match stderr.read(&mut buffer).await {
                    Ok(0) => break,
                    Ok(read) => {
                        let text = String::from_utf8_lossy(&buffer[..read]).into_owned();
                        handle.on_stderr(&text);
                    }
                    Err(_) => break,
                }
            }
        });
    }

    fn on_stderr(&self, text: &str) {
        let trimmed = text.trim();
        if !trimmed.is_empty() {
            self.set_error(trimmed.chars().take(8 * 1024).collect::<String>());
        }
        let text: String = text.chars().take(8 * 1024).collect();
        self.emit(server_envelope("stderr", json!({ "text": text })));
    }

    fn handle_parse_error(&self, line: &str, error: &str) {
        let line: String = line.chars().take(200).collect();
        self.set_error(format!("Failed to parse child rpc output: {line}"));
        self.emit(server_envelope(
            "parse-error",
            json!({ "line": line, "error": error }),
        ));
    }

    fn handle_line(&self, line: &str) {
        self.touch();
        let mut payload: Value = match serde_json::from_str(line) {
            Ok(payload) => payload,
            Err(error) => {
                self.handle_parse_error(line, &error.to_string());
                return;
            }
        };

        if payload.get("type").and_then(Value::as_str) == Some("response") {
            let response_id = payload.get("id").and_then(Value::as_str).map(str::to_owned);

            if payload.get("success").and_then(Value::as_bool) == Some(true) {
                self.remember_response(&payload);
            }

            if let Some(response_id) = response_id {
                let sender = self
                    .pending
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .remove(&response_id);
                if let Some(sender) = sender {
                    // A JSON-RPC response can be a protocol success with
                    // `success:false` (unknown command, no attached session,
                    // ...). Correlated callers must see that as a failure;
                    // otherwise `refresh` would cache a null `data` object and
                    // report a healthy parallel session.
                    let result = if payload.get("success").and_then(Value::as_bool) == Some(false) {
                        Err(payload
                            .get("error")
                            .and_then(Value::as_str)
                            .map(str::to_owned)
                            .unwrap_or_else(|| {
                                format!(
                                    "pi rpc command `{}` failed",
                                    payload
                                        .get("command")
                                        .and_then(Value::as_str)
                                        .unwrap_or("unknown")
                                )
                            }))
                    } else {
                        Ok(payload.clone())
                    };
                    let _ = sender.send(result);
                    // Correlated responses belong to the awaiting requester
                    // only. The bridge answers the phone request with its own
                    // response envelope; forwarding this raw line as an rpc
                    // event too would duplicate the same command/data. The
                    // relay consumes its pending mapping on the first frame,
                    // so the second copy is broadcast under the relay's
                    // `forwardId` to every subscriber. Notifications and
                    // uncorrelated responses still pass through below.
                    return;
                }
            }

            self.emit_rpc(payload);
            return;
        }

        self.update_live(&payload);
        if matches!(
            payload.get("type").and_then(Value::as_str),
            Some("tool_execution_update" | "tool_execution_end")
        ) {
            for key in ["partialResult", "result"] {
                if let Some(value) = payload.get_mut(key) {
                    trim_tool_text_parts(value, self.config.tool_text_cap_chars.max(1));
                }
            }
        }
        self.emit_rpc(payload);
    }

    fn remember_response(&self, payload: &Value) {
        let command = payload
            .get("command")
            .and_then(Value::as_str)
            .unwrap_or_default();
        let data = payload.get("data").cloned().unwrap_or(Value::Null);

        match command {
            "get_state" => {
                let pending = data.get("pendingMessageCount").and_then(Value::as_u64);
                let mut cache = self
                    .cache
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                cache.last_state = data;
                if let Some(pending) = pending {
                    cache.pending_queue_count = pending;
                }
            }
            "get_messages" => {
                if let Some(messages) = data.get("messages").and_then(Value::as_array) {
                    let mut cache = self
                        .cache
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner);
                    cache.first_user_preview = messages
                        .iter()
                        .find(|message| message.get("role").and_then(Value::as_str) == Some("user"))
                        .map(|message| content_to_preview_text(&message["content"]))
                        .filter(|preview| !preview.is_empty());
                    cache.last_user_preview = messages
                        .iter()
                        .rev()
                        .find(|message| message.get("role").and_then(Value::as_str) == Some("user"))
                        .map(|message| content_to_preview_text(&message["content"]))
                        .filter(|preview| !preview.is_empty());
                    let max = self.config.max_cached_messages.max(1);
                    let start = messages.len().saturating_sub(max);
                    cache.messages = messages[start..].to_vec();
                }
            }
            "get_commands" => {
                if let Some(commands) = data.get("commands").and_then(Value::as_array) {
                    self.cache
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner)
                        .commands = commands.clone();
                }
            }
            "new_session" | "switch_session" | "set_session_name" | "reload" => {
                let mut cache = self
                    .cache
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                cache.live_assistant = None;
                cache.live_tools.clear();
                cache.pending_ui = None;
            }
            _ => {}
        }
    }

    fn update_live(&self, payload: &Value) {
        let event_type = payload
            .get("type")
            .and_then(Value::as_str)
            .unwrap_or_default();
        let mut cache = self
            .cache
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);

        match event_type {
            "agent_start" => {
                set_state_bool(&mut cache.last_state, "isStreaming", true);
            }
            "agent_end" => {
                set_state_bool(&mut cache.last_state, "isStreaming", false);
                cache.live_assistant = None;
                cache.live_tools.clear();
            }
            "message_start" | "message_update" => {
                let message = payload.get("message");
                if message
                    .and_then(|message| message.get("role"))
                    .and_then(Value::as_str)
                    == Some("assistant")
                {
                    cache.live_assistant = message.cloned();
                }
            }
            "message_end" => {
                if payload
                    .get("message")
                    .and_then(|message| message.get("role"))
                    .and_then(Value::as_str)
                    == Some("assistant")
                {
                    cache.live_assistant = None;
                }
            }
            "tool_execution_start" => {
                let tool_call_id = payload
                    .get("toolCallId")
                    .and_then(Value::as_str)
                    .unwrap_or_default()
                    .to_owned();
                cache.live_tools.insert(
                    tool_call_id.clone(),
                    json!({
                        "toolCallId": tool_call_id,
                        "toolName": payload
                            .get("toolName")
                            .and_then(Value::as_str)
                            .unwrap_or("tool"),
                        "args": payload.get("args").cloned().unwrap_or_else(|| json!({})),
                        "partialResult": Value::Null,
                        "result": Value::Null,
                        "isError": false,
                        "startedAt": now_ms(),
                        "durationMs": Value::Null,
                    }),
                );
                trim_live_tools(&mut cache.live_tools, self.config.max_live_tools.max(1));
            }
            "tool_execution_update" => {
                update_live_tool(&mut cache.live_tools, payload, false);
                trim_live_tools(&mut cache.live_tools, self.config.max_live_tools.max(1));
            }
            "tool_execution_end" => {
                update_live_tool(&mut cache.live_tools, payload, true);
                trim_live_tools(&mut cache.live_tools, self.config.max_live_tools.max(1));
            }
            "extension_ui_request" => {
                let method = payload.get("method").and_then(Value::as_str);
                if matches!(method, Some("select" | "confirm" | "input" | "editor")) {
                    cache.pending_ui = Some(payload.clone());
                }
            }
            "compaction_start" => {
                set_state_bool(&mut cache.last_state, "isCompacting", true);
            }
            "compaction_end" => {
                set_state_bool(&mut cache.last_state, "isCompacting", false);
            }
            "queue_update" => {
                let steering = payload
                    .get("steering")
                    .and_then(Value::as_array)
                    .map_or(0, Vec::len);
                let follow_up = payload
                    .get("followUp")
                    .and_then(Value::as_array)
                    .map_or(0, Vec::len);
                let count = (steering + follow_up) as u64;
                cache.pending_queue_count = count;
                if let Some(state) = cache.last_state.as_object_mut() {
                    state.insert("pendingMessageCount".to_owned(), json!(count));
                }
            }
            _ => {}
        }
    }

    fn session_file(&self) -> Option<String> {
        self.cache
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .last_state
            .get("sessionFile")
            .and_then(Value::as_str)
            .filter(|file| !file.is_empty())
            .map(str::to_owned)
    }

    fn snapshot(&self) -> Value {
        let cache = self
            .cache
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        json!({
            "state": cache.last_state.clone(),
            "messages": cache.messages.clone(),
            "commands": cache.commands.clone(),
            "liveAssistantMessage": cache.live_assistant.clone(),
            "liveTools": cache.live_tools.values().cloned().collect::<Vec<_>>(),
        })
    }

    fn snapshot_event(&self) -> Value {
        let mut snapshot = self.snapshot();
        if let Some(object) = snapshot.as_object_mut() {
            object.insert("type".to_owned(), Value::String("snapshot".to_owned()));
            object.insert("sessionWorkerId".to_owned(), Value::String(self.id.clone()));
        }
        snapshot
    }

    fn summary(&self) -> SessionSummary {
        let cache = self
            .cache
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let state = cache.last_state.clone();
        let first_user_preview = cache.first_user_preview.clone();
        let last_user_preview = cache.last_user_preview.clone();
        let cached_message_count = cache.messages.len() as u64;
        let pending_queue_count = cache.pending_queue_count;
        let has_pending_ui_request = cache.pending_ui.is_some();
        let pending_ui_request = cache.pending_ui.as_ref().map(pending_ui_summary);
        drop(cache);

        let session_id = state
            .get("sessionId")
            .and_then(Value::as_str)
            .map(str::to_owned);
        let session_name = state
            .get("sessionName")
            .and_then(Value::as_str)
            .filter(|name| !name.is_empty())
            .map(str::to_owned);
        let model = model_from_state(&state);
        let message_count = state
            .get("messageCount")
            .and_then(Value::as_u64)
            .unwrap_or(cached_message_count);
        let pending_message_count = state
            .get("pendingMessageCount")
            .and_then(Value::as_u64)
            .unwrap_or(pending_queue_count);
        let is_streaming = state
            .get("isStreaming")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let is_compacting = state
            .get("isCompacting")
            .and_then(Value::as_bool)
            .unwrap_or(false);

        let label = session_name
            .clone()
            .or_else(|| first_user_preview.clone())
            .unwrap_or_else(|| match &session_id {
                Some(session_id) => format!("Session {}", short_id(session_id)),
                None => format!("Session {}", short_id(&self.id)),
            });
        let secondary_label = if session_name.is_some() {
            first_user_preview
                .clone()
                .or_else(|| session_id.as_deref().map(short_id))
                .unwrap_or_default()
        } else {
            session_id.as_deref().map(short_id).unwrap_or_default()
        };

        SessionSummary {
            id: self.id.clone(),
            kind: "parallel",
            session_id,
            session_file: state
                .get("sessionFile")
                .and_then(Value::as_str)
                .filter(|file| !file.is_empty())
                .map(str::to_owned),
            session_name,
            label,
            secondary_label,
            first_user_preview,
            last_user_preview,
            model,
            is_running: self.running.load(Ordering::Acquire),
            is_streaming,
            is_compacting,
            message_count,
            pending_message_count,
            has_pending_ui_request,
            pending_ui_request,
            last_error: self.error(),
            last_activity_at: self.last_activity_ms.load(Ordering::Relaxed),
            child_pid: {
                let pid = self.child_pid.load(Ordering::Relaxed);
                (pid != 0).then_some(pid)
            },
            cwd: self.cwd.to_string_lossy().into_owned(),
        }
    }

    async fn write_line(&self, line: String) -> Result<(), PoolError> {
        let sender = self
            .out_tx
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone();
        let Some(sender) = sender else {
            return Err(PoolError::NotRunning(self.id.clone()));
        };
        sender
            .send(line)
            .await
            .map_err(|_| PoolError::NotRunning(self.id.clone()))
    }

    async fn request(&self, command: Value, timeout: Duration) -> Result<Value, PoolError> {
        if !self.running.load(Ordering::Acquire) {
            return Err(PoolError::NotRunning(self.id.clone()));
        }

        let mut command = command;
        let object = command
            .as_object_mut()
            .ok_or_else(|| PoolError::Io("rpc command must be an object".to_owned()))?;
        if !object.contains_key("id") {
            let next = self.request_counter.fetch_add(1, Ordering::Relaxed) + 1;
            object.insert("id".to_owned(), Value::String(format!("srv-{next}")));
        }
        let request_id = object
            .get("id")
            .and_then(Value::as_str)
            .unwrap_or("srv-0")
            .to_owned();
        let command_name = object
            .get("type")
            .and_then(Value::as_str)
            .unwrap_or("unknown")
            .to_owned();
        // The phone routes dialog answers through `request` (they expect a
        // response), unlike other fire-and-forget Raw commands that use
        // `send_command`; clear the cached "needs input" state here too.
        if command_name == "extension_ui_response" {
            self.cache
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .pending_ui = None;
        }
        let line = serde_json::to_string(&command)
            .map_err(|error| PoolError::Io(format!("failed to encode rpc command: {error}")))?;

        let (sender, receiver) = oneshot::channel();
        self.pending
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .insert(request_id.clone(), sender);

        if let Err(error) = self.write_line(line).await {
            self.pending
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .remove(&request_id);
            return Err(error);
        }

        match tokio::time::timeout(timeout, receiver).await {
            Ok(Ok(Ok(payload))) => Ok(payload),
            Ok(Ok(Err(error))) => Err(PoolError::ChildError(error)),
            Ok(Err(_)) => Err(PoolError::ChildError(format!(
                "pi rpc exited while waiting for {command_name}"
            ))),
            Err(_) => {
                self.pending
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .remove(&request_id);
                Err(PoolError::Timeout {
                    command: command_name,
                    timeout_ms: timeout.as_millis() as u64,
                })
            }
        }
    }

    async fn send_command(&self, command: Value) -> Result<Option<String>, PoolError> {
        if !self.running.load(Ordering::Acquire) {
            return Err(PoolError::NotRunning(self.id.clone()));
        }

        let mut command = command;
        let object = command
            .as_object_mut()
            .ok_or_else(|| PoolError::Io("rpc command must be an object".to_owned()))?;
        let command_type = object
            .get("type")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_owned();

        if command_type == "extension_ui_response" {
            self.cache
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .pending_ui = None;
        } else if !object.contains_key("id") {
            let next = self.request_counter.fetch_add(1, Ordering::Relaxed) + 1;
            object.insert("id".to_owned(), Value::String(format!("cli-{next}")));
        }

        let request_id = object.get("id").and_then(Value::as_str).map(str::to_owned);
        let line = serde_json::to_string(&command)
            .map_err(|error| PoolError::Io(format!("failed to encode rpc command: {error}")))?;
        self.write_line(line).await?;
        Ok(request_id)
    }

    async fn restart(&self) -> Result<(), PoolError> {
        if self.disposed.load(Ordering::Acquire) {
            return Err(PoolError::Disposed);
        }
        let before = self.generation.load(Ordering::SeqCst);
        *self
            .last_error
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = String::new();
        if self.kill_tx.send(StopSignal::reload()).await.is_err() {
            return Err(PoolError::NotRunning(self.id.clone()));
        }

        let deadline = tokio::time::Instant::now() + self.config.start_timeout;
        loop {
            if self.generation.load(Ordering::SeqCst) != before
                && self.running.load(Ordering::Acquire)
            {
                return Ok(());
            }
            if !self.running.load(Ordering::Acquire) {
                let error = self.error();
                if !error.is_empty() {
                    return Err(PoolError::ChildError(error));
                }
            }
            if tokio::time::Instant::now() >= deadline {
                return Err(PoolError::Timeout {
                    command: "reload".to_owned(),
                    timeout_ms: self.config.start_timeout.as_millis() as u64,
                });
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    }

    async fn shutdown(&self) {
        self.disposed.store(true, Ordering::Release);
        let _ = self.kill_tx.send(StopSignal::stop()).await;

        // Reap the supervisor: it is what owns the `Child`, runs the tree kill
        // and clears `running`. A stop during a restart backoff is caught by
        // the supervisor's `select!`, so this also cancels pending restarts.
        let grace = self.config.kill_grace + Duration::from_millis(CLOSE_GRACE_MARGIN_MS);
        let join = self
            .supervisor
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .take();
        let mut escalated = false;
        if let Some(mut join) = join {
            tokio::select! {
                _ = &mut join => {}
                _ = tokio::time::sleep(grace) => {
                    // The child ignored the hard kill (or the supervisor is
                    // wedged): drop the task, which drops the `Child` and
                    // trips `kill_on_drop`, then report the escalation.
                    join.abort();
                    let _ = join.await;
                    escalated = true;
                }
            }
        }

        self.running.store(false, Ordering::Release);
        self.child_pid.store(0, Ordering::Relaxed);
        *self
            .out_tx
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = None;
        self.clear_live_cache();
        self.reject_pending("pi phone session stopped");

        if escalated {
            let message = format!(
                "pi rpc child did not exit within {}ms of the kill signal; supervisor aborted",
                grace.as_millis()
            );
            self.set_error(message.clone());
            self.emit(server_envelope(
                "agent-exit",
                json!({
                    "code": Value::Null,
                    "signal": Value::Null,
                    "message": message,
                }),
            ));
        }
    }

    fn begin_stop(&self) {
        self.disposed.store(true, Ordering::Release);
        // `Drop` cannot await the supervisor, so kill the tree synchronously
        // before waking it; `kill_on_drop` remains the last-resort backstop.
        let pid = self.child_pid.load(Ordering::Relaxed);
        if pid != 0 {
            kill_process_tree(pid);
        }
        let _ = self.kill_tx.try_send(StopSignal::stop());
    }
}

pub(super) fn set_state_bool(state: &mut Value, key: &str, value: bool) {
    if let Some(object) = state.as_object_mut() {
        object.insert(key.to_owned(), Value::Bool(value));
    }
}

pub(super) fn update_live_tool(
    tools: &mut BTreeMap<String, Value>,
    payload: &Value,
    finished: bool,
) {
    let tool_call_id = payload
        .get("toolCallId")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_owned();
    if tool_call_id.is_empty() {
        return;
    }

    let current = tools
        .get(&tool_call_id)
        .cloned()
        .unwrap_or_else(|| json!({}));
    let mut next = current.as_object().cloned().unwrap_or_default();
    next.insert("toolCallId".to_owned(), Value::String(tool_call_id.clone()));
    if let Some(tool_name) = payload.get("toolName") {
        next.insert("toolName".to_owned(), tool_name.clone());
    }
    if let Some(args) = payload.get("args") {
        next.insert("args".to_owned(), args.clone());
    }
    if let Some(partial) = payload.get("partialResult") {
        next.insert("partialResult".to_owned(), partial.clone());
    }
    if finished {
        if let Some(result) = payload.get("result") {
            next.insert("result".to_owned(), result.clone());
        }
        next.insert(
            "isError".to_owned(),
            payload
                .get("isError")
                .cloned()
                .unwrap_or(Value::Bool(false)),
        );
        let duration = next
            .get("startedAt")
            .and_then(Value::as_i64)
            .map(|started| now_ms().saturating_sub(started).max(0));
        next.insert(
            "durationMs".to_owned(),
            duration.map_or(Value::Null, |duration| json!(duration)),
        );
    } else {
        next.entry("result".to_owned()).or_insert(Value::Null);
        next.entry("isError".to_owned())
            .or_insert(Value::Bool(false));
        next.entry("durationMs".to_owned()).or_insert(Value::Null);
    }

    tools.insert(tool_call_id, Value::Object(next));
}

pub(super) fn trim_live_tools(tools: &mut BTreeMap<String, Value>, max: usize) {
    while tools.len() > max {
        let Some(first) = tools.keys().next().cloned() else {
            break;
        };
        tools.remove(&first);
    }
}

pub(super) fn model_from_state(state: &Value) -> Option<SessionModel> {
    let model = state.get("model")?.as_object()?;
    Some(SessionModel {
        id: model.get("id")?.as_str()?.to_owned(),
        name: model.get("name").and_then(Value::as_str).map(str::to_owned),
        provider: model
            .get("provider")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_owned(),
    })
}

pub(super) fn content_to_preview_text(content: &Value) -> String {
    let text = match content {
        Value::String(text) => text.clone(),
        Value::Array(parts) => parts
            .iter()
            .map(|part| match part.get("type").and_then(Value::as_str) {
                Some("text") => part
                    .get("text")
                    .and_then(Value::as_str)
                    .unwrap_or_default()
                    .to_owned(),
                Some("image") => "[image]".to_owned(),
                _ => String::new(),
            })
            .collect::<Vec<_>>()
            .join(" "),
        _ => String::new(),
    };
    text.split_whitespace().collect::<Vec<_>>().join(" ")
}

pub(super) fn short_id(value: &str) -> String {
    value.chars().take(8).collect()
}

pub(super) fn now_ms() -> i64 {
    pir_ai_types::util::now_ms() as i64
}

pub(super) struct PoolInner {
    config: Arc<PoolConfig>,
    sessions: Mutex<BTreeMap<String, Arc<SessionHandle>>>,
    events_tx: mpsc::Sender<SessionEvent>,
    next_id: AtomicU64,
    /// Reserved slots (live handles plus in-flight spawns). Released exactly
    /// once per reservation: on spawn failure, `stop`, or supervisor exit.
    session_count: AtomicUsize,
    disposed: Arc<AtomicBool>,
    /// Runtime auto-restart switch shared with every handle.
    auto_restart: Arc<AtomicBool>,
}

impl PoolInner {
    /// Called by a supervisor that will not restart again: drop the catalog
    /// row (if the pool still owns it) and release its slot.
    fn finalize_session(&self, session_id: &str) {
        let removed = self
            .sessions
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .remove(session_id)
            .is_some();
        if removed {
            self.release_slot();
        }
    }

    fn release_slot(&self) {
        let _ = self
            .session_count
            .try_update(Ordering::AcqRel, Ordering::Acquire, |count| {
                Some(count.saturating_sub(1))
            });
    }
}

/// Pool of parallel `pir --mode rpc` child sessions.
///
/// Drop kills every child (best effort; `kill_on_drop` is the backstop).
/// Explicit [`SessionPool::stop`] / [`SessionPool::shutdown`] await the kill.
pub struct SessionPool {
    inner: Arc<PoolInner>,
}

impl SessionPool {
    /// Create the pool and its bounded event receiver.
    pub fn new(config: PoolConfig) -> (Self, mpsc::Receiver<SessionEvent>) {
        let (events_tx, events_rx) = mpsc::channel(config.event_queue_capacity.max(1));
        let auto_restart = Arc::new(AtomicBool::new(config.auto_restart));
        let inner = Arc::new(PoolInner {
            config: Arc::new(config),
            sessions: Mutex::new(BTreeMap::new()),
            events_tx,
            next_id: AtomicU64::new(0),
            session_count: AtomicUsize::new(0),
            disposed: Arc::new(AtomicBool::new(false)),
            auto_restart,
        });
        (Self { inner }, events_rx)
    }

    /// Spawn a session in the pool's default cwd.
    pub fn spawn(&self, session_file: Option<String>) -> Result<String, PoolError> {
        let cwd = self.inner.config.cwd.clone();
        self.spawn_in(cwd, session_file)
    }

    /// The working directory new children use when no explicit one is given.
    pub fn default_cwd(&self) -> &Path {
        &self.inner.config.cwd
    }

    /// Spawn a session in an explicit cwd. Must be called inside a Tokio
    /// runtime: the pool starts reader/supervisor tasks immediately.
    pub fn spawn_in(
        &self,
        cwd: PathBuf,
        session_file: Option<String>,
    ) -> Result<String, PoolError> {
        if self.inner.disposed.load(Ordering::Acquire) {
            return Err(PoolError::Disposed);
        }
        if tokio::runtime::Handle::try_current().is_err() {
            return Err(PoolError::Spawn(
                "SessionPool::spawn requires a Tokio runtime".to_owned(),
            ));
        }

        let max = self.inner.config.max_sessions.max(1);
        let count = self.inner.session_count.fetch_add(1, Ordering::SeqCst) + 1;
        if count > max {
            self.inner.session_count.fetch_sub(1, Ordering::SeqCst);
            return Err(PoolError::TooManySessions { max });
        }

        let id = format!(
            "active-session-{}",
            self.inner.next_id.fetch_add(1, Ordering::SeqCst) + 1
        );
        let (handle, kill_rx) = SessionHandle::new(
            id.clone(),
            cwd.clone(),
            self.inner.config.clone(),
            self.inner.events_tx.clone(),
            self.inner.disposed.clone(),
            Arc::downgrade(&self.inner),
            self.inner.auto_restart.clone(),
        );

        let child = match spawn_child(&self.inner.config, &cwd, session_file.as_deref()) {
            Ok(child) => child,
            Err(error) => {
                self.inner.release_slot();
                return Err(PoolError::Spawn(error.to_string()));
            }
        };

        handle.on_spawned(child.id().unwrap_or(0));
        let (out_tx, out_rx) = mpsc::channel(self.inner.config.write_queue_capacity.max(1));
        *handle
            .out_tx
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(out_tx);
        // Register before spawning the supervisor so an immediate child exit
        // can always find (and remove) its row.
        self.inner
            .sessions
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .insert(id.clone(), handle.clone());
        handle.start_supervisor(child, kill_rx, out_rx);

        // A concurrent `shutdown` may have flipped `disposed` after the check
        // above; do not leave an orphan handle/slot behind.
        if self.inner.disposed.load(Ordering::Acquire) {
            self.inner.finalize_session(&id);
            handle.begin_stop();
            return Err(PoolError::Disposed);
        }

        Ok(id)
    }

    /// Stop one session and remove it from the catalog.
    pub async fn stop(&self, session_id: &str) -> Result<(), PoolError> {
        let handle = self
            .inner
            .sessions
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .remove(session_id)
            .ok_or_else(|| PoolError::UnknownSession(session_id.to_owned()))?;
        self.inner.release_slot();
        handle.shutdown().await;
        Ok(())
    }

    /// Stop every session.
    pub async fn shutdown(&self) {
        self.inner.disposed.store(true, Ordering::Release);
        let handles: Vec<Arc<SessionHandle>> = std::mem::take(
            &mut *self
                .inner
                .sessions
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner),
        )
        .into_values()
        .collect();
        for handle in &handles {
            handle.shutdown().await;
        }
        self.inner.session_count.store(0, Ordering::SeqCst);
    }

    /// Reserved pool slots: live sessions plus in-flight spawns. A dead child
    /// no longer counts once its supervisor finalizes the row.
    pub fn session_count(&self) -> usize {
        self.inner.session_count.load(Ordering::SeqCst)
    }

    /// Enable or disable auto-restart for every session (and future ones).
    /// The server lane can call this with the number of attached phone
    /// clients so an empty phone UI never keeps a crash loop alive.
    pub fn set_auto_restart(&self, enabled: bool) {
        self.inner.auto_restart.store(enabled, Ordering::Release);
    }

    /// Catalog rows, most recently active first (JS `sortedWorkers`).
    pub fn list(&self) -> Vec<SessionSummary> {
        let handles: Vec<Arc<SessionHandle>> = self
            .inner
            .sessions
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .values()
            .cloned()
            .collect();
        let mut summaries: Vec<SessionSummary> =
            handles.iter().map(|handle| handle.summary()).collect();
        summaries.sort_by_key(|summary| std::cmp::Reverse(summary.last_activity_at));
        summaries
    }

    pub fn session(&self, session_id: &str) -> Option<SessionSummary> {
        self.handle(session_id).ok().map(|handle| handle.summary())
    }

    pub fn is_running(&self, session_id: &str) -> bool {
        self.handle(session_id)
            .map(|handle| handle.running.load(Ordering::Acquire))
            .unwrap_or(false)
    }

    /// Cached snapshot in the JS `SessionSnapshot` shape.
    pub fn snapshot(&self, session_id: &str) -> Option<Value> {
        self.handle(session_id).ok().map(|handle| handle.snapshot())
    }

    /// Snapshot wrapped as a host event, ready for
    /// [`SessionBridge::dispatch_host_event`].
    pub fn snapshot_event(&self, session_id: &str) -> Option<Value> {
        self.handle(session_id)
            .ok()
            .map(|handle| handle.snapshot_event())
    }

    /// Session files of the currently pooled children, from their cached
    /// `get_state` (the phone host uses this to refuse deleting a live child's
    /// file through the parent's saved-session RPC).
    pub fn session_file_paths(&self) -> Vec<PathBuf> {
        let handles: Vec<Arc<SessionHandle>> = self
            .inner
            .sessions
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .values()
            .cloned()
            .collect();
        handles
            .iter()
            .filter_map(|handle| {
                let state = handle
                    .cache
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .last_state
                    .clone();
                state
                    .get("sessionFile")
                    .and_then(Value::as_str)
                    .filter(|path| !path.is_empty())
                    .map(PathBuf::from)
            })
            .collect()
    }

    /// JSON-lines request with response correlation (`srv-N` ids, timeout).
    pub async fn request(
        &self,
        session_id: &str,
        command: Value,
        timeout: Duration,
    ) -> Result<Value, PoolError> {
        let handle = self.handle(session_id)?;
        handle.request(command, timeout).await
    }

    /// Fire-and-forget client command (`cli-N` ids, `extension_ui_response`
    /// handled locally).
    pub async fn send_command(
        &self,
        session_id: &str,
        command: Value,
    ) -> Result<Option<String>, PoolError> {
        let handle = self.handle(session_id)?;
        handle.send_command(command).await
    }

    /// Refresh the cached `get_state` / `get_messages` / `get_commands`
    /// concurrently, like the JS `refreshCachedSnapshot`.
    pub async fn refresh(&self, session_id: &str, timeout: Duration) -> Result<Value, PoolError> {
        let (state, messages, commands) = tokio::join!(
            self.request(session_id, json!({ "type": "get_state" }), timeout),
            self.request(session_id, json!({ "type": "get_messages" }), timeout),
            self.request(session_id, json!({ "type": "get_commands" }), timeout),
        );
        state?;
        messages?;
        commands?;
        self.snapshot(session_id)
            .ok_or_else(|| PoolError::UnknownSession(session_id.to_owned()))
    }

    /// Port of `PhoneSessionWorker.reload`: refuse while streaming/compacting,
    /// restart the child silently, then refresh the cache.
    pub async fn reload(&self, session_id: &str) -> Result<(), PoolError> {
        let handle = self.handle(session_id)?;
        let state = handle
            .request(
                json!({ "type": "get_state" }),
                self.inner.config.request_timeout,
            )
            .await?;
        let data = state.get("data").cloned().unwrap_or(Value::Null);
        if data.get("isStreaming").and_then(Value::as_bool) == Some(true) {
            return Err(PoolError::ChildError(
                "Wait for the current response to finish before reloading.".to_owned(),
            ));
        }
        if data.get("isCompacting").and_then(Value::as_bool) == Some(true) {
            return Err(PoolError::ChildError(
                "Wait for compaction to finish before reloading.".to_owned(),
            ));
        }

        if let Some(session_file) = data.get("sessionFile").and_then(Value::as_str) {
            if !session_file.is_empty() {
                let mut cache = handle
                    .cache
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                if let Some(object) = cache.last_state.as_object_mut() {
                    object.insert(
                        "sessionFile".to_owned(),
                        Value::String(session_file.to_owned()),
                    );
                }
            }
        }

        handle.restart().await?;
        self.refresh(session_id, self.inner.config.request_timeout)
            .await?;
        Ok(())
    }

    /// Number of events dropped because the consumer's queue was full.
    pub fn dropped_events(&self, session_id: &str) -> u64 {
        self.handle(session_id)
            .map(|handle| handle.dropped_events.load(Ordering::Relaxed))
            .unwrap_or(0)
    }

    fn handle(&self, session_id: &str) -> Result<Arc<SessionHandle>, PoolError> {
        self.inner
            .sessions
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .get(session_id)
            .cloned()
            .ok_or_else(|| PoolError::UnknownSession(session_id.to_owned()))
    }
}

impl Drop for SessionPool {
    fn drop(&mut self) {
        self.inner.disposed.store(true, Ordering::Release);
        let handles: Vec<Arc<SessionHandle>> = self
            .inner
            .sessions
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .values()
            .cloned()
            .collect();
        for handle in handles {
            handle.begin_stop();
        }
    }
}

pub(super) fn spawn_child(
    config: &PoolConfig,
    cwd: &Path,
    session_file: Option<&str>,
) -> io::Result<Child> {
    if config.executable.as_os_str().is_empty() {
        // Never fall back to a bare `pir` name: on Windows that resolves
        // through the search path (current directory included).
        return Err(io::Error::new(
            io::ErrorKind::NotFound,
            "cannot resolve the pi-phone child executable (current_exe failed); \
             set PoolConfig::executable explicitly",
        ));
    }
    let mut command = Command::new(&config.executable);
    command.args(&config.args);
    if let Some(session_file) = session_file {
        command.arg("--session").arg(session_file);
    }
    command
        .current_dir(cwd)
        .env("PI_PHONE_CHILD", "1")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    for (key, value) in &config.env {
        command.env(key, value);
    }
    // A pool child is its own invocation: never inherit the parent's `--check`
    // floor through the process environment (the plugin-consumed handoff is
    // process-local, so a child must not re-arm it).
    command.env_remove("PIR_CHECK");
    #[cfg(unix)]
    command.process_group(0);
    command.spawn()
}

async fn kill_tree_and_child(child: &mut Child, pid: u32) {
    if pid != 0 {
        #[cfg(windows)]
        {
            // `taskkill` blocks; keep it off the Tokio worker that drives the
            // session supervisor.
            let _ = tokio::task::spawn_blocking(move || kill_process_tree(pid)).await;
        }
        #[cfg(not(windows))]
        {
            kill_process_tree(pid);
        }
    }
    let _ = child.start_kill();
}

pub(super) fn kill_process_tree(pid: u32) {
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;

        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        // Trusted absolute path (never a bare name from PATH / the current
        // directory) plus the no-default-current-directory search policy.
        let system_root = std::env::var_os("SystemRoot")
            .filter(|value| !value.is_empty())
            .unwrap_or_else(|| std::ffi::OsString::from(r"C:\Windows"));
        let _ = std::process::Command::new(
            std::path::Path::new(&system_root)
                .join("System32")
                .join("taskkill.exe"),
        )
        .args(["/PID", &pid.to_string(), "/T", "/F"])
        .env("NoDefaultCurrentDirectoryInExePath", "1")
        .creation_flags(CREATE_NO_WINDOW)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status();
    }
    #[cfg(unix)]
    {
        let Ok(pid) = libc::pid_t::try_from(pid) else {
            return;
        };
        // The child was spawned with `process_group(0)`, so its pgid is its
        // pid: SIGKILL the whole group instead of only the direct child.
        // SAFETY: `kill` takes no pointers and only acts on the pid/pgid it is
        // given. `pid` originated from `Child::id()` and both call sites skip a
        // zero pid (the supervisor's `pid != 0` guard and `begin_stop`), while
        // `pid_t::try_from` rejects values that do not fit a positive `pid_t`;
        // `pid` is therefore a live child pid and `-pid` its process group.
        // Both return values are checked, so a failed group kill falls back to
        // signalling the direct child.
        #[expect(
            unsafe_code,
            reason = "libc::kill SIGKILLs the child process group we spawned"
        )]
        unsafe {
            if libc::kill(-pid, libc::SIGKILL) != 0 {
                libc::kill(pid, libc::SIGKILL);
            }
        }
    }
    #[cfg(not(any(windows, unix)))]
    {
        let _ = pid;
    }
}

/// Exponential backoff for crash restarts: `restart_delay * 2^(attempt-1)`,
/// capped at [`PoolConfig::restart_backoff_max`].
pub(super) fn restart_delay(config: &PoolConfig, attempt: u32) -> Duration {
    let factor = 1_u32 << attempt.saturating_sub(1).min(5);
    config
        .restart_delay
        .saturating_mul(factor)
        .min(config.restart_backoff_max)
}

/// Read one line with a hard byte cap. Returns `Ok(None)` at EOF.
///
/// `truncated` is true when the line was longer than `max_bytes`; the buffer
/// holds the prefix only and the rest of the line is discarded. This replaces
/// the JS unbounded `stdoutBuffer += chunk`.
#[doc(hidden)]
pub async fn read_bounded_line<R>(
    reader: &mut R,
    buffer: &mut Vec<u8>,
    max_bytes: usize,
) -> io::Result<Option<bool>>
where
    R: tokio::io::AsyncBufRead + Unpin,
{
    buffer.clear();
    let mut truncated = false;

    loop {
        let available = reader.fill_buf().await?;
        if available.is_empty() {
            return Ok(if buffer.is_empty() {
                None
            } else {
                Some(truncated)
            });
        }

        let (chunk, found_newline, consumed) =
            match available.iter().position(|byte| *byte == b'\n') {
                Some(position) => (&available[..position], true, position + 1),
                None => (available, false, available.len()),
            };

        let remaining = max_bytes.saturating_sub(buffer.len());
        if remaining == 0 {
            truncated = true;
        } else {
            let take = chunk.len().min(remaining);
            buffer.extend_from_slice(&chunk[..take]);
            if take < chunk.len() {
                truncated = true;
            }
        }

        reader.consume(consumed);

        if found_newline {
            if buffer.last() == Some(&b'\r') {
                buffer.pop();
            }
            return Ok(Some(truncated));
        }
    }
}
