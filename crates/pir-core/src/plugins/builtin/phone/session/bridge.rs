use super::*;
use std::time::{Duration, Instant};

/// Bridge limits. All queues are bounded; the defaults are chosen for one phone
/// (the JS server allows a single client, this port allows up to 8).
#[derive(Debug, Clone)]
pub struct BridgeConfig {
    /// Host event queue. Backpressure on [`SessionBridge::host_sender`] callers.
    pub inbound_capacity: usize,
    /// Per-subscriber JSON line queue.
    pub client_queue_capacity: usize,
    /// Per-subscriber queued-byte budget. A line that would push the client
    /// past this (or [`Self::total_queue_bytes`]) closes it as
    /// [`CloseReason::SlowConsumer`]; coalescible updates are evicted first.
    pub client_queue_bytes: usize,
    /// Queued-byte budget summed over every subscriber.
    pub total_queue_bytes: usize,
    /// Subscribers allowed at once.
    pub max_clients: usize,
    /// Trailing messages in a snapshot.
    pub snapshot_message_window: usize,
    /// Largest `earlier-messages` page.
    pub earlier_page_max: usize,
    /// Characters kept from one tool text part.
    pub tool_text_cap_chars: usize,
    /// Host commands one bridge may run detached at once. The relay read loop
    /// must not spawn an unbounded task per client line: a client that floods
    /// long host commands (`/approvals`, a dialog) would otherwise grow memory
    /// without limit. A line over the cap is answered with `client-error`.
    pub max_inflight_commands: usize,
}

impl Default for BridgeConfig {
    fn default() -> Self {
        Self {
            inbound_capacity: 256,
            client_queue_capacity: 256,
            client_queue_bytes: DEFAULT_CLIENT_QUEUE_BYTES,
            total_queue_bytes: DEFAULT_TOTAL_QUEUE_BYTES,
            max_clients: 8,
            snapshot_message_window: SNAPSHOT_MESSAGE_WINDOW,
            earlier_page_max: EARLIER_MESSAGE_PAGE_MAX,
            tool_text_cap_chars: TOOL_TEXT_CAP_CHARS,
            max_inflight_commands: DEFAULT_MAX_INFLIGHT_COMMANDS,
        }
    }
}

/// Why a subscriber stopped receiving lines.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CloseReason {
    /// The client's queue filled; it was dropped instead of growing memory.
    SlowConsumer,
    /// The bridge was closed (server stop / host feed closed).
    ServerClosed,
    /// The server lane dropped the [`BridgeSubscriber`].
    ClientDropped,
}

impl CloseReason {
    fn code(self) -> u8 {
        match self {
            Self::SlowConsumer => 1,
            Self::ServerClosed => 2,
            Self::ClientDropped => 3,
        }
    }

    fn from_code(code: u8) -> Option<Self> {
        match code {
            1 => Some(Self::SlowConsumer),
            2 => Some(Self::ServerClosed),
            3 => Some(Self::ClientDropped),
            _ => None,
        }
    }
}

/// Bridge admission errors.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SubscribeError {
    /// The bridge has been closed.
    Closed,
    /// `max_clients` subscribers are already attached.
    TooManyClients { max: usize },
}

impl std::fmt::Display for SubscribeError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Closed => write!(formatter, "phone bridge is closed"),
            Self::TooManyClients { max } => {
                write!(formatter, "phone bridge already has {max} clients")
            }
        }
    }
}

impl std::error::Error for SubscribeError {}

/// Snapshot of the bridge counters (monotonic except the queued-byte gauge).
#[derive(Debug, Clone, Copy, Default, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct BridgeStats {
    pub host_events: u64,
    pub mapped_events: u64,
    pub ignored_events: u64,
    pub lines_sent: u64,
    pub slow_clients_dropped: u64,
    pub clients_rejected: u64,
    pub commands: u64,
    pub command_errors: u64,
    /// Updates folded into an already-queued update line.
    pub coalesced_updates: u64,
    /// Updates dropped because no queued update could absorb them.
    pub dropped_updates: u64,
    /// Bytes currently queued across every subscriber.
    pub queued_bytes: u64,
    /// High-water mark of [`Self::queued_bytes`].
    pub peak_queued_bytes: u64,
}

#[derive(Debug, Default)]
pub(super) struct BridgeStatsAtomic {
    host_events: AtomicU64,
    mapped_events: AtomicU64,
    ignored_events: AtomicU64,
    lines_sent: AtomicU64,
    slow_clients_dropped: AtomicU64,
    clients_rejected: AtomicU64,
    commands: AtomicU64,
    command_errors: AtomicU64,
    coalesced_updates: AtomicU64,
    dropped_updates: AtomicU64,
    peak_queued_bytes: AtomicUsize,
}

impl BridgeStatsAtomic {
    fn snapshot(&self) -> BridgeStats {
        BridgeStats {
            host_events: self.host_events.load(Ordering::Relaxed),
            mapped_events: self.mapped_events.load(Ordering::Relaxed),
            ignored_events: self.ignored_events.load(Ordering::Relaxed),
            lines_sent: self.lines_sent.load(Ordering::Relaxed),
            slow_clients_dropped: self.slow_clients_dropped.load(Ordering::Relaxed),
            clients_rejected: self.clients_rejected.load(Ordering::Relaxed),
            commands: self.commands.load(Ordering::Relaxed),
            command_errors: self.command_errors.load(Ordering::Relaxed),
            coalesced_updates: self.coalesced_updates.load(Ordering::Relaxed),
            dropped_updates: self.dropped_updates.load(Ordering::Relaxed),
            queued_bytes: 0,
            peak_queued_bytes: self.peak_queued_bytes.load(Ordering::Relaxed) as u64,
        }
    }
}

#[derive(Debug, Default)]
pub(super) struct ClientControl {
    reason: AtomicU8,
}

impl ClientControl {
    fn new() -> Self {
        Self::default()
    }

    fn reason(&self) -> Option<CloseReason> {
        CloseReason::from_code(self.reason.load(Ordering::Acquire))
    }

    fn set(&self, reason: CloseReason) {
        let _ = self
            .reason
            .compare_exchange(0, reason.code(), Ordering::AcqRel, Ordering::Acquire);
    }
}

/// How a queued line participates in overload handling.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum LineClass {
    /// High-frequency streaming update; can be coalesced or dropped.
    Update,
    /// Lifecycle/response line that must survive an update flood.
    Terminal,
    /// Everything else; dropped only when no update can make room.
    Other,
}

impl LineClass {
    fn is_update(self) -> bool {
        matches!(self, Self::Update)
    }
}

pub(super) fn classify_line(value: &Value) -> LineClass {
    let payload_type = value
        .get("payload")
        .and_then(|payload| payload.get("type"))
        .and_then(Value::as_str);
    match payload_type {
        Some("message_update" | "tool_execution_update") => LineClass::Update,
        Some("message_end" | "agent_end" | "response" | "tool_execution_end") => {
            LineClass::Terminal
        }
        _ => match value.get("event").and_then(Value::as_str) {
            Some("agent-exit") => LineClass::Terminal,
            _ => LineClass::Other,
        },
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum EnqueueOutcome {
    Sent,
    Coalesced,
    Dropped,
    OverBudget,
}

#[derive(Default)]
pub(super) struct ClientQueueState {
    lines: VecDeque<(String, LineClass)>,
    bytes: usize,
    closed: bool,
}

/// Per-client queue with both a line cap and a byte budget. The bridge is the
/// only producer and the WebSocket writer the only consumer; `Notify` replaces
/// the mpsc channel so queued updates can be coalesced under pressure.
pub(super) struct ClientQueue {
    state: Mutex<ClientQueueState>,
    notify: Notify,
}

/// The per-client and shared byte/line budgets one enqueue is checked
/// against.
pub(super) struct QueueBudget<'a> {
    max_lines: usize,
    max_bytes: usize,
    total_bytes: &'a AtomicUsize,
    total_max: usize,
}

impl ClientQueue {
    fn new() -> Self {
        Self {
            state: Mutex::new(ClientQueueState::default()),
            notify: Notify::new(),
        }
    }

    /// Mark closed. Already-queued lines stay readable so the writer can
    /// flush them before the close frame; their bytes stay accounted.
    fn close(&self) {
        self.state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .closed = true;
        self.notify.notify_one();
    }

    /// Drop any undelivered lines and return how many bytes were released.
    fn discard(&self) -> usize {
        let mut state = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let bytes = state.bytes;
        state.lines.clear();
        state.bytes = 0;
        bytes
    }

    fn try_pop(&self) -> Option<String> {
        let mut state = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let (line, _) = state.lines.pop_front()?;
        state.bytes = state.bytes.saturating_sub(line.len());
        Some(line)
    }

    async fn recv(&self) -> Option<String> {
        loop {
            if let Some(line) = self.try_pop() {
                return Some(line);
            }
            if self
                .state
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .closed
            {
                return None;
            }
            self.notify.notified().await;
        }
    }

    fn push(&self, line: String, class: LineClass, budget: QueueBudget<'_>) -> EnqueueOutcome {
        let mut state = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if state.closed {
            return EnqueueOutcome::Dropped;
        }
        let len = line.len();
        let max_lines = budget.max_lines.max(1);
        let max_bytes = budget.max_bytes.max(1);
        let total_max = budget.total_max.max(1);

        if class.is_update() {
            if len > max_bytes {
                // This update can never fit; keep the queue intact.
                return EnqueueOutcome::Dropped;
            }
            if state.lines.len() < max_lines
                && state.bytes + len <= max_bytes
                && reserve_bytes(budget.total_bytes, len, total_max)
            {
                state.bytes += len;
                state.lines.push_back((line, class));
                drop(state);
                self.notify.notify_one();
                return EnqueueOutcome::Sent;
            }
            // Full: evict the oldest queued update (it is superseded by this
            // one) and append the newest at the tail, preserving order.
            if let Some(index) = state
                .lines
                .iter()
                .position(|(_, existing)| existing.is_update())
            {
                let Some((removed, _)) = state.lines.remove(index) else {
                    return EnqueueOutcome::Dropped;
                };
                state.bytes = state.bytes.saturating_sub(removed.len());
                budget
                    .total_bytes
                    .fetch_sub(removed.len(), Ordering::AcqRel);
                if state.bytes + len <= max_bytes
                    && reserve_bytes(budget.total_bytes, len, total_max)
                {
                    state.bytes += len;
                    state.lines.push_back((line, class));
                    drop(state);
                    self.notify.notify_one();
                    return EnqueueOutcome::Coalesced;
                }
            }
            return EnqueueOutcome::Dropped;
        }

        // A terminal/other line must survive: evict queued updates to fit.
        while state.lines.len() >= max_lines || state.bytes + len > max_bytes {
            let Some(index) = state
                .lines
                .iter()
                .position(|(_, existing)| existing.is_update())
            else {
                return EnqueueOutcome::OverBudget;
            };
            let Some((removed, _)) = state.lines.remove(index) else {
                return EnqueueOutcome::OverBudget;
            };
            state.bytes = state.bytes.saturating_sub(removed.len());
            budget
                .total_bytes
                .fetch_sub(removed.len(), Ordering::AcqRel);
        }
        if !reserve_bytes(budget.total_bytes, len, total_max) {
            return EnqueueOutcome::OverBudget;
        }
        state.bytes += len;
        state.lines.push_back((line, class));
        drop(state);
        self.notify.notify_one();
        EnqueueOutcome::Sent
    }
}

pub(super) fn reserve_bytes(counter: &AtomicUsize, amount: usize, max: usize) -> bool {
    if amount == 0 {
        return true;
    }
    counter
        .try_update(Ordering::AcqRel, Ordering::Acquire, |current| {
            current.checked_add(amount).filter(|next| *next <= max)
        })
        .is_ok()
}

pub(super) struct ClientEntry {
    queue: Arc<ClientQueue>,
    /// Per-connection line cap (`subscribe_with_capacity`).
    queue_capacity: usize,
    control: Arc<ClientControl>,
    /// `(sessionWorkerId, serialized commands)` of the last snapshot sent.
    last_commands: Mutex<Option<(String, String)>>,
    next_request_id: AtomicU64,
    active_session: Mutex<Option<String>>,
}

pub(super) struct BridgeRunner {
    host_rx: mpsc::Receiver<Value>,
    wake_rx: mpsc::Receiver<()>,
}

pub(super) struct BridgeInner {
    config: BridgeConfig,
    host: Arc<dyn HostCommands>,
    clients: Mutex<HashMap<u64, ClientEntry>>,
    next_client_id: AtomicU64,
    stats: BridgeStatsAtomic,
    /// Sum of every subscriber's queued bytes.
    queued_bytes: AtomicUsize,
    /// Dialog-class `extension_ui_request` payload summaries awaiting an
    /// answer, keyed by the session worker id (`parent-session` or
    /// `active-session-N`) and then by request id. This is the live "needs
    /// input" source the status/catalog surface and the approval inbox read;
    /// entries are dropped when the matching `extension_ui_response` arrives.
    pending_ui: Mutex<HashMap<String, BTreeMap<String, Value>>>,
    closed: AtomicBool,
    wake_tx: mpsc::Sender<()>,
    /// Permits for detached client commands; the count is
    /// [`BridgeConfig::max_inflight_commands`].
    inflight_commands: Arc<tokio::sync::Semaphore>,
}

/// Methods that block the extension until the user answers; notification-only
/// requests (`notify`, `setTitle`, widget updates, ...) are not "needs input".
pub(super) fn is_blocking_ui_method(method: Option<&str>) -> bool {
    matches!(method, Some("select" | "confirm" | "input" | "editor"))
}

/// JSON-safe summary of one dialog-class `extension_ui_request`. It is what
/// the pending-UI tracker stores, what catalog rows advertise, and what the
/// phone approval inbox renders — enough for an approver to decide without
/// forwarding the full extension payload.
pub fn pending_ui_summary(payload: &Value) -> Value {
    let text = |key: &str, cap: usize| {
        payload
            .get(key)
            .and_then(Value::as_str)
            .map(|value| value.chars().take(cap).collect::<String>())
            .unwrap_or_default()
    };
    // Normalized `{value, label}` entries: a native `UiService::select` carries
    // an opaque `value` (the foreman approval picker's `approve:p3`) that the
    // answer must echo back, not the display label. Plain strings normalize to
    // `{value: text, label: text}` so the phone's answer path has one shape.
    let options = payload
        .get("options")
        .and_then(Value::as_array)
        .map(|options| {
            options
                .iter()
                .filter_map(|option| match option {
                    Value::String(text) => Some(json!({ "value": text, "label": text })),
                    Value::Object(object) => {
                        let value = object
                            .get("value")
                            .or_else(|| object.get("label"))
                            .and_then(Value::as_str)
                            .unwrap_or_default()
                            .chars()
                            .take(500)
                            .collect::<String>();
                        let label = object
                            .get("label")
                            .or_else(|| object.get("value"))
                            .and_then(Value::as_str)
                            .unwrap_or_default()
                            .chars()
                            .take(500)
                            .collect::<String>();
                        Some(json!({ "value": value, "label": label }))
                    }
                    _ => None,
                })
                .take(20)
                .collect::<Vec<_>>()
        })
        .unwrap_or_default();
    json!({
        "id": text("id", 200),
        "method": text("method", 32),
        "title": text("title", 200),
        "message": text("message", 500),
        "options": options,
        "placeholder": text("placeholder", 200),
    })
}

impl BridgeInner {
    /// Remember/answer a dialog-class UI request. Pool child events arrive as
    /// `{channel:"rpc", ...}`, parent events as raw `{type:...}` payloads.
    fn track_pending_ui_event(&self, event: &Value) {
        let inner = if event.get("channel").and_then(Value::as_str) == Some("rpc") {
            event.get("payload").unwrap_or(event)
        } else {
            event
        };
        if inner.get("type").and_then(Value::as_str) != Some("extension_ui_request")
            || !is_blocking_ui_method(inner.get("method").and_then(Value::as_str))
        {
            return;
        }
        let Some(id) = inner.get("id").and_then(Value::as_str) else {
            return;
        };
        let session_id = event
            .get("sessionWorkerId")
            .and_then(Value::as_str)
            .or_else(|| inner.get("sessionWorkerId").and_then(Value::as_str))
            .unwrap_or(pir_builtin_phone::PARENT_SESSION_ID);
        self.pending_ui
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .entry(session_id.to_owned())
            .or_default()
            .insert(id.to_owned(), pending_ui_summary(inner));
    }

    fn pending_ui_info(&self, session_id: &str) -> Option<Value> {
        self.pending_ui
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .get(session_id)
            .and_then(|requests| requests.values().last().cloned())
    }

    fn clear_pending_ui(&self, session_id: &str, request_id: &str) {
        let mut pending = self
            .pending_ui
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(ids) = pending.get_mut(session_id) {
            ids.remove(request_id);
            if ids.is_empty() {
                pending.remove(session_id);
            }
        }
    }

    fn has_pending_ui(&self, session_id: &str) -> bool {
        self.pending_ui
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .get(session_id)
            .is_some_and(|ids| !ids.is_empty())
    }

    fn drop_client(&self, client_id: u64, reason: CloseReason) {
        let entry = self
            .clients
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .remove(&client_id);
        if let Some(entry) = entry {
            crate::ext_diag!("[phone] drop bridge client {client_id}: {reason:?}");
            entry.control.set(reason);
            entry.queue.close();
        }
    }

    fn send_to_client(&self, client_id: u64, line: String, class: LineClass) {
        let outcome = {
            let clients = self
                .clients
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            match clients.get(&client_id) {
                Some(entry) => entry.queue.push(
                    line,
                    class,
                    QueueBudget {
                        max_lines: entry.queue_capacity,
                        max_bytes: self.config.client_queue_bytes,
                        total_bytes: &self.queued_bytes,
                        total_max: self.config.total_queue_bytes,
                    },
                ),
                None => return,
            }
        };
        self.account_outcome(outcome);
        if matches!(outcome, EnqueueOutcome::OverBudget) {
            self.drop_client(client_id, CloseReason::SlowConsumer);
        }
    }

    fn account_outcome(&self, outcome: EnqueueOutcome) {
        match outcome {
            EnqueueOutcome::Sent | EnqueueOutcome::Coalesced => {
                self.stats.lines_sent.fetch_add(1, Ordering::Relaxed);
                if matches!(outcome, EnqueueOutcome::Coalesced) {
                    self.stats.coalesced_updates.fetch_add(1, Ordering::Relaxed);
                }
                let queued = self.queued_bytes.load(Ordering::Relaxed);
                self.stats
                    .peak_queued_bytes
                    .fetch_max(queued, Ordering::Relaxed);
            }
            EnqueueOutcome::Dropped => {
                self.stats.dropped_updates.fetch_add(1, Ordering::Relaxed);
            }
            EnqueueOutcome::OverBudget => {
                self.stats
                    .slow_clients_dropped
                    .fetch_add(1, Ordering::Relaxed);
            }
        }
    }
}

/// A bounded phone-client subscription. Each item is one complete JSON line
/// (no trailing newline), ready for a WebSocket text frame.
pub struct BridgeSubscriber {
    id: u64,
    queue: Arc<ClientQueue>,
    control: Arc<ClientControl>,
    inner: Arc<BridgeInner>,
}

impl BridgeSubscriber {
    pub fn id(&self) -> u64 {
        self.id
    }

    /// Next JSON line. `None` means the client was dropped (check
    /// [`Self::close_reason`]) or the bridge closed.
    pub async fn recv(&mut self) -> Option<String> {
        let line = self.queue.recv().await;
        if let Some(line) = &line {
            self.inner
                .queued_bytes
                .fetch_sub(line.len(), Ordering::AcqRel);
        }
        line
    }

    /// Non-blocking receive.
    pub fn try_recv(&mut self) -> Option<String> {
        let line = self.queue.try_pop();
        if let Some(line) = &line {
            self.inner
                .queued_bytes
                .fetch_sub(line.len(), Ordering::AcqRel);
        }
        line
    }

    pub fn close_reason(&self) -> Option<CloseReason> {
        self.control.reason()
    }

    pub fn is_open(&self) -> bool {
        self.control.reason().is_none()
    }
}

impl Drop for BridgeSubscriber {
    fn drop(&mut self) {
        self.inner.drop_client(self.id, CloseReason::ClientDropped);
        // The entry may already be gone (slow-consumer drop), but the queue
        // can still hold lines that were never read. Release their bytes.
        let released = self.queue.discard();
        if released > 0 {
            self.inner
                .queued_bytes
                .fetch_sub(released, Ordering::AcqRel);
        }
    }
}

/// Fan-out hub between the host session and phone WebSocket clients.
///
/// Cheap to clone; all clones share the client registry and host feed.
/// One client line whose synchronous preparation has run (the parts the next
/// line must observe) and whose host dispatch is still pending.
pub(super) struct PreparedClientLine {
    client_id: u64,
    command: PhoneCommand,
    parsed: Value,
    request_id: String,
    active_session_id: Option<String>,
}

/// Outcome of the synchronous half of a client line.
///
/// `Ready` is transient (consumed immediately by the dispatch call), so the
/// size difference between variants does not accumulate; boxing it would
/// allocate on every accepted line instead.
#[allow(clippy::large_enum_variant)]
pub(super) enum PreparedLine {
    /// The client id is not registered (dropped or closed bridge).
    UnknownClient,
    /// The line was invalid; a `client-error` was sent and nothing is queued.
    Answered,
    /// Ready for the host dispatch.
    Ready(PreparedClientLine),
}

#[derive(Clone)]
pub struct SessionBridge {
    inner: Arc<BridgeInner>,
    runner: Arc<Mutex<Option<BridgeRunner>>>,
}

impl SessionBridge {
    /// Create a bridge around an existing host event receiver. The caller must
    /// drive it with [`Self::run`] (or use [`Self::start`]).
    pub fn new(
        config: BridgeConfig,
        host: Arc<dyn HostCommands>,
        host_rx: mpsc::Receiver<Value>,
    ) -> Self {
        let (wake_tx, wake_rx) = mpsc::channel(1);
        let inflight_commands = Arc::new(tokio::sync::Semaphore::new(
            config.max_inflight_commands.max(1),
        ));
        Self {
            inner: Arc::new(BridgeInner {
                config,
                host,
                clients: Mutex::new(HashMap::new()),
                next_client_id: AtomicU64::new(0),
                stats: BridgeStatsAtomic::default(),
                queued_bytes: AtomicUsize::new(0),
                pending_ui: Mutex::new(HashMap::new()),
                closed: AtomicBool::new(false),
                wake_tx,
                inflight_commands,
            }),
            runner: Arc::new(Mutex::new(Some(BridgeRunner { host_rx, wake_rx }))),
        }
    }

    /// Create the inbound host channel and spawn the fan-out task.
    ///
    /// Requires a Tokio runtime. Returns the bridge and the sender the host
    /// uses to publish events (bounded by `config.inbound_capacity`).
    pub fn start(config: BridgeConfig, host: Arc<dyn HostCommands>) -> (Self, mpsc::Sender<Value>) {
        let (host_tx, host_rx) = mpsc::channel(config.inbound_capacity.max(1));
        let bridge = Self::new(config, host, host_rx);
        let runner = bridge.clone();
        tokio::spawn(async move {
            runner.run().await;
        });
        (bridge, host_tx)
    }

    /// Drive the inbound event loop. Safe to call once; later calls return
    /// immediately. The loop ends when every host sender is dropped or
    /// [`Self::close`] is called, and then closes all subscribers.
    pub async fn run(&self) {
        let taken = self
            .runner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .take();
        let Some(BridgeRunner {
            mut host_rx,
            mut wake_rx,
        }) = taken
        else {
            return;
        };

        loop {
            tokio::select! {
                event = host_rx.recv() => {
                    match event {
                        Some(event) => self.dispatch_host_event(event),
                        None => break,
                    }
                }
                _ = wake_rx.recv() => {
                    if self.inner.closed.load(Ordering::Acquire) {
                        break;
                    }
                }
            }
        }

        self.inner.closed.store(true, Ordering::Release);
        let ids: Vec<u64> = self
            .inner
            .clients
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .keys()
            .copied()
            .collect();
        for id in ids {
            self.inner.drop_client(id, CloseReason::ServerClosed);
        }
    }

    /// Attach a phone client with the configured queue size.
    pub fn subscribe(&self) -> Result<BridgeSubscriber, SubscribeError> {
        self.subscribe_with_capacity(self.inner.config.client_queue_capacity)
    }

    /// Attach a phone client with an explicit queue size (tests, or a server
    /// lane that wants a different bound per connection).
    pub fn subscribe_with_capacity(
        &self,
        capacity: usize,
    ) -> Result<BridgeSubscriber, SubscribeError> {
        if self.inner.closed.load(Ordering::Acquire) {
            return Err(SubscribeError::Closed);
        }

        let mut clients = self
            .inner
            .clients
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let max = self.inner.config.max_clients.max(1);
        if clients.len() >= max {
            drop(clients);
            self.inner
                .stats
                .clients_rejected
                .fetch_add(1, Ordering::Relaxed);
            return Err(SubscribeError::TooManyClients { max });
        }

        let id = self.inner.next_client_id.fetch_add(1, Ordering::SeqCst) + 1;
        let queue = Arc::new(ClientQueue::new());
        let control = Arc::new(ClientControl::new());
        clients.insert(
            id,
            ClientEntry {
                queue: queue.clone(),
                queue_capacity: capacity.max(1),
                control: control.clone(),
                last_commands: Mutex::new(None),
                next_request_id: AtomicU64::new(0),
                active_session: Mutex::new(None),
            },
        );

        Ok(BridgeSubscriber {
            id,
            queue,
            control,
            inner: self.inner.clone(),
        })
    }

    /// Remove a client (normally done by dropping its [`BridgeSubscriber`]).
    pub fn disconnect_client(&self, client_id: u64) {
        self.inner
            .drop_client(client_id, CloseReason::ClientDropped);
    }

    /// Bind a client to a session without a client-side `session-select` line
    /// (used after `session-spawn` when the host has created the new session).
    pub fn set_client_session(&self, client_id: u64, session_id: Option<String>) {
        let clients = self
            .inner
            .clients
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(entry) = clients.get(&client_id) {
            *entry
                .active_session
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner) = session_id;
        }
    }

    pub fn client_count(&self) -> usize {
        self.inner
            .clients
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .len()
    }

    pub fn stats(&self) -> BridgeStats {
        let mut stats = self.inner.stats.snapshot();
        stats.queued_bytes = self.inner.queued_bytes.load(Ordering::Relaxed) as u64;
        stats
    }

    /// Test probe: detached-command slots still available. Returns to the cap
    /// once every accepted command settles.
    #[doc(hidden)]
    pub fn inflight_command_slots_for_tests(&self) -> usize {
        self.inner.inflight_commands.available_permits()
    }

    /// Whether `session_id` has a dialog-class UI request still awaiting an
    /// answer. `parent-session` is the live CLI session; pool children use
    /// their `active-session-N` worker id.
    pub fn pending_ui_request(&self, session_id: &str) -> bool {
        self.inner.has_pending_ui(session_id)
    }

    /// Summary of the dialog-class UI request currently waiting on
    /// `session_id`, if any (newest when several are queued).
    pub fn pending_ui_request_info(&self, session_id: &str) -> Option<Value> {
        self.inner.pending_ui_info(session_id)
    }

    /// Map one host event and fan it out. Public so a host can publish without
    /// the channel; `start`'s sender is the normal path.
    pub fn dispatch_host_event(&self, event: Value) {
        if self.inner.closed.load(Ordering::Acquire) {
            return;
        }
        self.inner.stats.host_events.fetch_add(1, Ordering::Relaxed);
        self.inner.track_pending_ui_event(&event);

        match map_host_event(&event, &self.inner.config) {
            Some(MappedEvent::Line(envelope)) => {
                self.inner
                    .stats
                    .mapped_events
                    .fetch_add(1, Ordering::Relaxed);
                let class = classify_line(&envelope);
                self.broadcast_line(envelope.to_string(), class);
            }
            Some(MappedEvent::Snapshot {
                worker_id,
                envelope,
                commands,
            }) => {
                self.inner
                    .stats
                    .mapped_events
                    .fetch_add(1, Ordering::Relaxed);
                self.broadcast_snapshot(worker_id, envelope, commands);
            }
            None => {
                self.inner
                    .stats
                    .ignored_events
                    .fetch_add(1, Ordering::Relaxed);
            }
        }
    }

    fn broadcast_line(&self, line: String, class: LineClass) {
        let mut dropped = Vec::new();
        {
            let clients = self
                .inner
                .clients
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            for (id, entry) in clients.iter() {
                let outcome = entry.queue.push(
                    line.clone(),
                    class,
                    QueueBudget {
                        max_lines: entry.queue_capacity,
                        max_bytes: self.inner.config.client_queue_bytes,
                        total_bytes: &self.inner.queued_bytes,
                        total_max: self.inner.config.total_queue_bytes,
                    },
                );
                self.inner.account_outcome(outcome);
                if matches!(outcome, EnqueueOutcome::OverBudget) {
                    dropped.push(*id);
                }
            }
        }
        let queued = self.inner.queued_bytes.load(Ordering::Relaxed);
        self.inner
            .stats
            .peak_queued_bytes
            .fetch_max(queued, Ordering::Relaxed);
        for id in dropped {
            self.inner.drop_client(id, CloseReason::SlowConsumer);
        }
    }

    fn broadcast_snapshot(&self, worker_id: String, envelope: Value, commands: Option<Value>) {
        let Some(commands) = commands else {
            self.broadcast_line(envelope.to_string(), LineClass::Terminal);
            return;
        };

        let signature = commands.to_string();
        let mut dropped = Vec::new();
        {
            let clients = self
                .inner
                .clients
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            for (id, entry) in clients.iter() {
                let include_commands = {
                    let mut last = entry
                        .last_commands
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner);
                    let unchanged = last.as_ref().is_some_and(|(worker, previous)| {
                        worker == &worker_id && previous == &signature
                    });
                    if !unchanged {
                        *last = Some((worker_id.clone(), signature.clone()));
                    }
                    !unchanged
                };

                let line = if include_commands {
                    let mut with_commands = envelope.clone();
                    if let Some(object) = with_commands.as_object_mut() {
                        object.insert("commands".to_owned(), commands.clone());
                    }
                    with_commands.to_string()
                } else {
                    envelope.to_string()
                };

                let outcome = entry.queue.push(
                    line,
                    LineClass::Terminal,
                    QueueBudget {
                        max_lines: entry.queue_capacity,
                        max_bytes: self.inner.config.client_queue_bytes,
                        total_bytes: &self.inner.queued_bytes,
                        total_max: self.inner.config.total_queue_bytes,
                    },
                );
                self.inner.account_outcome(outcome);
                if matches!(outcome, EnqueueOutcome::OverBudget) {
                    dropped.push(*id);
                }
            }
        }
        let queued = self.inner.queued_bytes.load(Ordering::Relaxed);
        self.inner
            .stats
            .peak_queued_bytes
            .fetch_max(queued, Ordering::Relaxed);
        for id in dropped {
            self.inner.drop_client(id, CloseReason::SlowConsumer);
        }
    }

    /// Handle one inbound WebSocket text frame. Returns `false` when the client
    /// is unknown (for example after it was dropped as slow).
    ///
    /// Parse/validation errors are reported to the client as
    /// `server/client-error`, matching the JS server. Host errors become a
    /// failed `response` for commands that expect one.
    pub async fn handle_client_line(&self, client_id: u64, line: &str) -> bool {
        match self.prepare_client_line(client_id, line) {
            PreparedLine::UnknownClient => false,
            PreparedLine::Answered => true,
            PreparedLine::Ready(prepared) => {
                self.finish_client_line(prepared).await;
                true
            }
        }
    }

    /// Bind this relay connection's logical session for the next line.
    ///
    /// One agent WebSocket multiplexes every phone user of the device (and
    /// every parent/parallel session they view). The relay stamps each
    /// command/resync envelope with the user's selected `sessionId`; that is
    /// the only per-command routing information. The binding is applied from
    /// the read loop BEFORE `prepare_client_line` captures it, so two commands
    /// for different sessions cannot race each other.
    ///
    /// Without this, selecting a parallel child once left the bridge bound to
    /// it: a later parent command was dispatched to the child, its response was
    /// tagged with the child's worker id, and the relay's pending entry (keyed
    /// by the parent) never matched — the phone waited forever while the agent
    /// looked perfectly healthy.
    pub fn bind_client_session(&self, client_id: u64, session_id: &str) -> bool {
        let clients = self
            .inner
            .clients
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        match clients.get(&client_id) {
            Some(entry) => {
                *entry
                    .active_session
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner) =
                    Some(session_id.to_owned());
                true
            }
            None => false,
        }
    }

    /// [`Self::handle_client_line`] for the relay read loop: everything the
    /// bridge does SYNCHRONOUSLY (parse, `session-select` binding, pending-UI
    /// clearing) runs before this returns, so the next line sees the new
    /// binding; the host dispatch and reply run on a spawned task.
    ///
    /// A long host command (e.g. `/approvals`, which waits on a dialog) must
    /// not block the relay read loop: the phone's `extension_ui_response` has
    /// to be able to arrive while the command that opened the dialog is still
    /// awaiting its reply.
    pub fn handle_client_line_detached(&self, client_id: u64, line: &str) -> bool {
        // The synchronous half runs HERE (parse + session-select binding +
        // pending-UI clear): the very next line the relay forwards observes
        // the new binding regardless of which task settles first.
        let prepared = match self.prepare_client_line(client_id, line) {
            PreparedLine::UnknownClient => return false,
            PreparedLine::Answered => return true,
            PreparedLine::Ready(prepared) => prepared,
        };
        // Bound the detached fan-out: a client flooding long host commands
        // would otherwise spawn one task per line without limit. A command
        // over the cap is refused with `client-error`; the permit is released
        // when its task settles (a dropped task drops the permit).
        let permit = match Arc::clone(&self.inner.inflight_commands).try_acquire_owned() {
            Ok(permit) => permit,
            Err(_) => {
                self.send_client_error(
                    client_id,
                    &format!(
                        "too many commands in flight (limit {})",
                        self.inner.config.max_inflight_commands.max(1)
                    ),
                );
                return true;
            }
        };
        match tokio::runtime::Handle::try_current() {
            Ok(handle) => {
                let bridge = self.clone();
                handle.spawn(async move {
                    let _permit = permit;
                    bridge.finish_client_line(prepared).await;
                });
                true
            }
            Err(_) => {
                // No runtime to spawn onto (only reachable from a synchronous
                // embedder): the dispatch could never run, so report it honestly
                // instead of applying half a line.
                crate::ext_diag!(
                    "[phone] cannot dispatch a client line without an async runtime; dropped"
                );
                false
            }
        }
    }

    /// The synchronous preparation half of [`Self::handle_client_line`]:
    /// parse, bind `session-select`, mark an answered dialog's pending state
    /// cleared. A malformed line is answered with a `client-error` and reported
    /// as [`PreparedLine::Answered`] (the original `handle_client_line` still
    /// returned `true` for it: the line was accepted and handled).
    fn prepare_client_line(&self, client_id: u64, line: &str) -> PreparedLine {
        if self.inner.closed.load(Ordering::Acquire) {
            return PreparedLine::UnknownClient;
        }

        let next_request_id = {
            let clients = self
                .inner
                .clients
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            match clients.get(&client_id) {
                Some(entry) => entry.next_request_id.fetch_add(1, Ordering::Relaxed) + 1,
                None => return PreparedLine::UnknownClient,
            }
        };

        let parsed: Value = match serde_json::from_str(line) {
            Ok(value) => value,
            Err(error) => {
                self.send_client_error(client_id, &format!("Invalid JSON from client: {error}"));
                return PreparedLine::Answered;
            }
        };

        let command = match parse_client_message(&parsed) {
            Ok(command) => command,
            Err(error) => {
                self.send_client_error(client_id, &error);
                return PreparedLine::Answered;
            }
        };

        if let PhoneCommand::SessionSelect { session_id } = &command {
            let clients = self
                .inner
                .clients
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if let Some(entry) = clients.get(&client_id) {
                *entry
                    .active_session
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(session_id.clone());
            }
        }

        let active_session_id = {
            let clients = self
                .inner
                .clients
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            clients.get(&client_id).and_then(|entry| {
                entry
                    .active_session
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .clone()
            })
        };

        let request_id =
            client_request_id(&parsed).unwrap_or_else(|| format!("cli-{next_request_id}"));

        // Answering a dialog resolves its "needs input" mark before the host
        // dispatch runs (an unknown id is a harmless no-op).
        if let PhoneCommand::Raw { command } = &command {
            if command.get("type").and_then(Value::as_str) == Some("extension_ui_response") {
                let answered = command
                    .get("id")
                    .and_then(Value::as_str)
                    .unwrap_or_default();
                self.inner.clear_pending_ui(
                    active_session_id
                        .as_deref()
                        .unwrap_or(pir_builtin_phone::PARENT_SESSION_ID),
                    answered,
                );
            }
        }

        PreparedLine::Ready(PreparedClientLine {
            client_id,
            command,
            parsed,
            request_id,
            active_session_id,
        })
    }

    /// The asynchronous half of [`Self::handle_client_line`]: host dispatch
    /// and the reply/broadcast envelopes.
    async fn finish_client_line(&self, prepared: PreparedClientLine) {
        let PreparedClientLine {
            client_id,
            command,
            parsed,
            request_id,
            active_session_id,
        } = prepared;
        self.inner.stats.commands.fetch_add(1, Ordering::Relaxed);
        let forwarded = ForwardedCommand {
            command: command.clone(),
            raw: parsed,
            request_id: Some(request_id.clone()),
            client_id,
            active_session_id: active_session_id.clone(),
        };

        // A host dispatch that never returns (a lock leak, a wedged provider
        // call) leaves the phone waiting forever while the relay still sees a
        // healthy socket. Log progress every 30s so the stall is visible in
        // `<agentDir>/pir.log`; the command itself still runs to completion.
        let started = Instant::now();
        let mut dispatch = self.inner.host.dispatch(forwarded);
        let mut report_after = Duration::from_secs(30);
        let reply = loop {
            tokio::select! {
                reply = &mut dispatch => break reply,
                _ = tokio::time::sleep(report_after) => {
                    crate::ext_diag!(
                        "[phone] dispatch for `{}` still running after {}s",
                        command.wire_name(),
                        started.elapsed().as_secs()
                    );
                    report_after += Duration::from_secs(30);
                }
            }
        };
        match reply {
            Ok(reply) => {
                for event in reply.broadcast {
                    self.dispatch_host_event(event);
                }

                if command.expects_response() || reply.data.is_some() {
                    let mut payload = Map::new();
                    payload.insert("type".to_owned(), Value::String("response".to_owned()));
                    payload.insert("id".to_owned(), Value::String(request_id));
                    payload.insert(
                        "command".to_owned(),
                        Value::String(command.wire_name().to_owned()),
                    );
                    payload.insert("success".to_owned(), Value::Bool(true));
                    if let Some(data) = reply.data {
                        payload.insert("data".to_owned(), data);
                    }
                    let mut envelope = json!({
                        "channel": "rpc",
                        "payload": Value::Object(payload),
                    });
                    // Tag the reply with the session it answers so a relay
                    // routes it to the subscriber's pending command; without
                    // this the frame would be attributed to `parent-session`
                    // and a pool child's reply would never settle the phone's
                    // request.
                    if let Some(worker_id) = active_session_id.clone() {
                        envelope["sessionWorkerId"] = Value::String(worker_id);
                    }
                    self.inner
                        .send_to_client(client_id, envelope.to_string(), LineClass::Terminal);
                }
            }
            Err(error) => {
                self.inner
                    .stats
                    .command_errors
                    .fetch_add(1, Ordering::Relaxed);
                if command.expects_response() {
                    let mut envelope = json!({
                        "channel": "rpc",
                        "payload": {
                            "type": "response",
                            "id": request_id,
                            "command": command.wire_name(),
                            "success": false,
                            "error": error,
                        },
                    });
                    if let Some(worker_id) = active_session_id.clone() {
                        envelope["sessionWorkerId"] = Value::String(worker_id);
                    }
                    self.inner
                        .send_to_client(client_id, envelope.to_string(), LineClass::Terminal);
                } else {
                    self.send_client_error(client_id, &error);
                }
            }
        }
    }

    fn send_client_error(&self, client_id: u64, message: &str) {
        let envelope = server_envelope("client-error", json!({ "message": message }));
        self.inner
            .send_to_client(client_id, envelope.to_string(), LineClass::Terminal);
    }

    /// Stop accepting events and close every subscriber with
    /// [`CloseReason::ServerClosed`].
    pub fn close(&self) {
        self.inner.closed.store(true, Ordering::Release);
        let ids: Vec<u64> = self
            .inner
            .clients
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .keys()
            .copied()
            .collect();
        for id in ids {
            self.inner.drop_client(id, CloseReason::ServerClosed);
        }
        let _ = self.inner.wake_tx.try_send(());
    }
}
