//! Live subagent activity: the host-side run list, the compact status
//! widget, and the keyboard-selectable overlay.
//!
//! The tool streams per-task partials through `tool_execution_update`; this
//! module adds the pieces partials cannot provide: a stable run id, a
//! per-task abort handle, and a list that survives between updates. The
//! overlay is an ordinary native `ctx.ui.custom` component, so it uses the
//! same focus/admission/settlement path as every other TUI overlay.

use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, RwLock};
use std::time::{Duration, Instant};

use serde_json::Value as JsonValue;

use super::results::{is_failed, SingleResult, UsageTotals};
use crate::plugins::services::{
    DialogOptions, EventService, FactoryRenderContext, NotifyLevel, OverlayComponent,
    OverlayComponentFactory, OverlayDone, UiService, WidgetFactory, WidgetPlacement,
};
use pir_ai_types::AbortSignal;

/// How long a finished run stays visible in the compact widget.
const RECENT_WINDOW: Duration = Duration::from_secs(12);
/// Minimum spacing between throttled widget repaints. Forced state changes
/// (start/finish/abort) bypass it.
const WIDGET_REPAINT_INTERVAL: Duration = Duration::from_millis(250);
/// Per-run retention caps. The tool block/transcript already carries the full
/// result; the activity board only needs a readable preview, and 64 runs must
/// not pin 64 full model outputs in memory.
const MAX_TASK_CHARS: usize = 512;
const MAX_OUTPUT_CHARS: usize = pir_builtin_subagent::RETAINED_TRANSCRIPT_TEXT_CHARS;
const MAX_ERROR_CHARS: usize = 4 * 1024;
const MAX_LAST_CHARS: usize = 240;
/// Widget key (the TUI factory registry slot).
pub const WIDGET_KEY: &str = "subagents";
/// Bus channel the activity board publishes its per-run progress rows on.
///
/// A whole snapshot on every publish (`{workers: [run rows]}`), so a lost
/// message cannot make a consumer drift; the row shape is
/// [`RunSnapshot::to_progress_row`] (no transcripts). The mode host subscribes
/// to show what each worker is doing in the band and the foreman panel.
pub const SUBAGENTS_PROGRESS_CHANNEL: &str = "subagents_progress";
/// Overlay command/shortcut.
pub const COMMAND_NAME: &str = "subagents";
pub const SHORTCUT: &str = "ctrl+shift+a";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RunState {
    Running,
    Done,
    Failed,
    Aborted,
}

impl RunState {
    fn glyph(self) -> &'static str {
        match self {
            Self::Running => "◐",
            Self::Done => "✓",
            Self::Failed => "✗",
            Self::Aborted => "⊘",
        }
    }

    fn label(self) -> &'static str {
        match self {
            Self::Running => "running",
            Self::Done => "done",
            Self::Failed => "failed",
            Self::Aborted => "aborted",
        }
    }
}

#[derive(Debug, Clone)]
pub struct RunSnapshot {
    pub id: u64,
    pub agent: String,
    pub task: String,
    pub mode: &'static str,
    pub step: Option<usize>,
    pub state: RunState,
    pub elapsed: Duration,
    pub finished: Option<Instant>,
    pub turns: u64,
    /// input + output + cache_read (the headline token count).
    pub tokens: u64,
    pub input: u64,
    pub output_tokens: u64,
    pub cache_read: u64,
    pub cache_write: u64,
    pub cost: f64,
    pub model: Option<String>,
    pub last: String,
    pub output: String,
    pub error: Option<String>,
    /// Bounded transcript the child session produced so far.
    ///
    /// The overlay renders a run's preview from `output`; a full view switch
    /// (`ctrl+shift+s`) needs the conversation itself. Each entry is the
    /// `bounded_messages_json` projection, so this carries the same 50 KB /
    /// per-result budget the parent tool result already pays.
    pub messages: Arc<[JsonValue]>,
    /// Agent-to-agent messages exchanged OUTSIDE the child's model turns:
    /// the parent's `send_to_agent` text and the child's `send_to_parent`
    /// replies, each with its direction.
    ///
    /// Kept separate from `messages` on purpose: `messages` is the child's
    /// model transcript (what it sent to the provider), while this is the
    /// coordination channel between the two agents. The view renders this as
    /// its own timestamped thread so a parent instruction and a child report
    /// are visibly not model turns.
    pub chat: Arc<[JsonValue]>,
}

struct RunEntry {
    id: u64,
    agent: String,
    task: String,
    mode: &'static str,
    step: Option<usize>,
    state: RunState,
    started: Instant,
    finished: Option<Instant>,
    usage: UsageTotals,
    model: Option<String>,
    last: String,
    output: String,
    messages: Arc<[JsonValue]>,
    chat: Mutex<Vec<JsonValue>>,
    error: Option<String>,
    signal: AbortSignal,
}

impl RunEntry {
    fn snapshot(&self) -> RunSnapshot {
        RunSnapshot {
            id: self.id,
            agent: self.agent.clone(),
            task: self.task.clone(),
            mode: self.mode,
            step: self.step,
            state: self.state,
            elapsed: self
                .finished
                .unwrap_or_else(Instant::now)
                .saturating_duration_since(self.started),
            finished: self.finished,
            turns: self.usage.turns,
            tokens: self
                .usage
                .input
                .saturating_add(self.usage.output)
                .saturating_add(self.usage.cache_read),
            input: self.usage.input,
            output_tokens: self.usage.output,
            cache_read: self.usage.cache_read,
            cache_write: self.usage.cache_write,
            cost: self.usage.cost,
            model: self.model.clone(),
            last: self.last.clone(),
            output: self.output.clone(),
            error: self.error.clone(),
            messages: Arc::clone(&self.messages),
            chat: Arc::from(
                self.chat
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .clone(),
            ),
        }
    }
}

impl RunSnapshot {
    /// Project one run into the JSON row the host hands a front end
    /// (`PluginHost::subagent_run_rows`).
    ///
    /// A front end without the `subagent` feature cannot name [`RunSnapshot`],
    /// so the trait that crosses that boundary carries JSON instead. The field
    /// names are the wire contract; `state` is the stable label
    /// (`running`/`done`/`failed`/`aborted`) rather than the enum, and the
    /// duration travels in milliseconds so a consumer formats it on its own
    /// clock (the row is a point-in-time snapshot, not a live cell).
    pub fn to_row(&self) -> JsonValue {
        serde_json::json!({
            "id": self.id,
            "agent": self.agent,
            "task": self.task,
            "mode": self.mode,
            "step": self.step,
            "state": self.state.label(),
            "elapsed_ms": u64::try_from(self.elapsed.as_millis()).unwrap_or(u64::MAX),
            "finished": self.finished.is_some(),
            "turns": self.turns,
            "tokens": self.tokens,
            "input": self.input,
            "output_tokens": self.output_tokens,
            "output": self.output,
            "cache_read": self.cache_read,
            "cache_write": self.cache_write,
            "cost": self.cost,
            "model": self.model,
            "last": self.last,
            "error": self.error,
            "messages": self.messages.as_ref(),
            "chat": self.chat.as_ref(),
        })
    }

    /// Project one run into the compact progress row published on
    /// [`SUBAGENTS_PROGRESS_CHANNEL`]: the fields a progress view (band,
    /// foreman panel) reads, without the bounded transcript or chat thread.
    pub fn to_progress_row(&self) -> JsonValue {
        serde_json::json!({
            "id": self.id,
            "agent": self.agent,
            "task": self.task,
            "mode": self.mode,
            "step": self.step,
            "state": self.state.label(),
            "elapsed_ms": u64::try_from(self.elapsed.as_millis()).unwrap_or(u64::MAX),
            "finished": self.finished.is_some(),
            "turns": self.turns,
            "tokens": self.tokens,
            "input": self.input,
            "output_tokens": self.output_tokens,
            "output": self.output,
            "cache_read": self.cache_read,
            "cache_write": self.cache_write,
            "cost": self.cost,
            "model": self.model,
            "last": self.last,
            "error": self.error,
        })
    }
}

/// A started run: the id the overlay selects and the signal it can abort.
pub struct RunHandle {
    pub id: u64,
    pub signal: AbortSignal,
}

/// The transport behind a live child: an in-process session handle, or the
/// stdin writer of a `pir rpc` child process.
#[derive(Clone)]
enum LiveBackend {
    /// Inline executor: the child owns its own `run_child` future, and a
    /// finished run must not be kept alive by the board.
    Inline(std::sync::Weak<crate::agent_session::AgentSession>),
    /// Process executor: JSON-lines requests to the child's RPC stdin.
    Process(tokio::sync::mpsc::UnboundedSender<String>),
}

/// A live child the parent can talk to (`send_to_agent`).
///
/// Holds a WEAK session reference for the inline executor; the child owns its
/// own lifetime (its `run_child` future), and a finished run must not be kept
/// alive by the board that reports on it. `steer`/`follow_up` are the
/// session's own synchronous, lock-free enqueue paths, so a message reaches a
/// running child without blocking the sender.
#[derive(Clone)]
pub struct LiveChild {
    pub run_id: u64,
    pub agent: String,
    backend: LiveBackend,
}

impl std::fmt::Debug for LiveChild {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("LiveChild")
            .field("run_id", &self.run_id)
            .field("agent", &self.agent)
            .finish()
    }
}

impl LiveChild {
    /// Queue a message for delivery at the child's next turn boundary.
    ///
    /// Returns `None` when the child has already settled (its session
    /// dropped), otherwise the real disposition. `steer` lands before the
    /// next model request (the child can still change course this run);
    /// `follow_up` lands once it would otherwise stop.
    pub fn send(&self, text: &str, steer: bool) -> Option<crate::agent_session::Disposition> {
        match &self.backend {
            LiveBackend::Inline(session) => {
                let session = session.upgrade()?;
                Some(if steer {
                    session.steer(text)
                } else {
                    session.follow_up(text)
                })
            }
            LiveBackend::Process(sender) => {
                static REQUEST_ID: AtomicU64 = AtomicU64::new(1);
                let request_id = REQUEST_ID.fetch_add(1, Ordering::Relaxed);
                let kind = if steer { "steer" } else { "follow_up" };
                let line = serde_json::json!({
                    "id": request_id,
                    "type": kind,
                    "text": text,
                })
                .to_string();
                sender.send(line).ok()?;
                // The RPC response only confirms the request was accepted;
                // the child's turn-boundary delivery is asynchronous.
                Some(crate::agent_session::Disposition::Queued)
            }
        }
    }

    /// Whether the child is still alive (a message would reach it).
    pub fn is_alive(&self) -> bool {
        match &self.backend {
            LiveBackend::Inline(session) => session.strong_count() > 0,
            LiveBackend::Process(sender) => !sender.is_closed(),
        }
    }
}

/// The mutex-guarded board shared with the widget. Kept separate from the
/// plugin-facing handle so the widget factory never holds a cycle back to the
/// UI service.
struct ActivityData {
    runs: Mutex<Vec<RunEntry>>,
    /// Live child sessions by run id, for parent → child messages.
    live: Mutex<Vec<LiveChild>>,
}

impl ActivityData {
    fn snapshots(&self) -> Vec<RunSnapshot> {
        let runs = self
            .runs
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let mut snapshots: Vec<RunSnapshot> = runs.iter().map(RunEntry::snapshot).collect();
        snapshots.sort_by_key(|snapshot| snapshot.id);
        snapshots
    }

    /// Project the compact progress rows directly from the runs.
    ///
    /// [`RunEntry::snapshot`] clones each run's bounded transcript (`chat`)
    /// and retained output so the full agent view can be handed out; the
    /// progress bus drops both. Building a snapshot here made every
    /// begin/update/finish pay that copy for rows the consumer never reads.
    /// Take the runs lock once and project only the progress fields.
    fn progress_rows(&self) -> Vec<JsonValue> {
        let runs = self
            .runs
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let mut rows: Vec<(u64, JsonValue)> = runs
            .iter()
            .map(|run| {
                (
                    run.id,
                    serde_json::json!({
                        "id": run.id,
                        "agent": run.agent,
                        "task": run.task,
                        "mode": run.mode,
                        "step": run.step,
                        "state": run.state.label(),
                        "elapsed_ms": u64::try_from(
                            run.finished
                                .unwrap_or_else(Instant::now)
                                .saturating_duration_since(run.started)
                                .as_millis(),
                        )
                        .unwrap_or(u64::MAX),
                        "finished": run.finished.is_some(),
                        "turns": run.usage.turns,
                        "tokens": run
                            .usage
                            .input
                            .saturating_add(run.usage.output)
                            .saturating_add(run.usage.cache_read),
                        "input": run.usage.input,
                        "output_tokens": run.usage.output,
                        "output": run.output,
                        "cache_read": run.usage.cache_read,
                        "cache_write": run.usage.cache_write,
                        "cost": run.usage.cost,
                        "model": run.model,
                        "last": run.last,
                        "error": run.error,
                    }),
                )
            })
            .collect();
        rows.sort_by_key(|(id, _)| *id);
        rows.into_iter().map(|(_, row)| row).collect()
    }
}

/// Shared activity board. One instance belongs to the `subagent` builtin and
/// is cloned into the tool, the overlay factory and the widget.
pub struct SubagentActivity {
    data: Arc<ActivityData>,
    next_id: AtomicU64,
    ui: RwLock<Option<Arc<dyn UiService>>>,
    /// Session event bus the progress snapshot is published on (bound from
    /// `SubagentPlugin::on_context`), so a consumer like the mode host can
    /// observe per-run progress without polling the board.
    events: RwLock<Option<Arc<dyn EventService>>>,
    /// Last widget registration instant, for the partial-update throttle.
    last_widget_repaint: Mutex<Option<Instant>>,
    /// Last progress-bus publish instant, throttled independently of the
    /// widget. A headless host (no UI) never updates `last_widget_repaint`,
    /// so sharing it made every partial publish unthrottled there; a UI host
    /// dropped bus rows inside the widget's own 250 ms window.
    last_publish: Mutex<Option<Instant>>,
    /// Append-only coordination journal (`<session>.agents.jsonl`), bound
    /// from `SubagentPlugin::on_context`. The board itself is in-memory; the
    /// journal is what survives a restart for audit and foreman reports.
    journal: RwLock<Option<std::path::PathBuf>>,
    /// Serializes journal appends so two runs cannot interleave one line.
    journal_lock: Mutex<()>,
}

impl Default for SubagentActivity {
    fn default() -> Self {
        Self::new()
    }
}

impl SubagentActivity {
    pub fn new() -> Self {
        Self {
            data: Arc::new(ActivityData {
                runs: Mutex::new(Vec::new()),
                live: Mutex::new(Vec::new()),
            }),
            next_id: AtomicU64::new(1),
            ui: RwLock::new(None),
            events: RwLock::new(None),
            last_widget_repaint: Mutex::new(None),
            last_publish: Mutex::new(None),
            journal: RwLock::new(None),
            journal_lock: Mutex::new(()),
        }
    }

    /// Bind (or clear) the append-only coordination journal. The path is the
    /// session transcript plus `.agents.jsonl`, mirroring the plan/mode
    /// sidecars.
    pub fn bind_journal(&self, path: Option<std::path::PathBuf>) {
        *self
            .journal
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = path;
    }

    /// Append one chat exchange to the journal, if bound. Best effort: a
    /// read-only home directory must not break the tool result.
    fn journal_append(&self, run_id: u64, from: &str, kind: &str, text: &str) {
        let Some(path) = self
            .journal
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
        else {
            return;
        };
        let entry = serde_json::json!({
            "runId": run_id,
            "from": from,
            "kind": kind,
            "text": text,
            "ts": std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|elapsed| elapsed.as_millis() as u64)
                .unwrap_or(0),
        });
        let _guard = self
            .journal_lock
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let Ok(mut file) = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(&path)
        else {
            return;
        };
        use std::io::Write as _;
        let _ = writeln!(file, "{entry}");
    }

    /// Register the live child session driving `run_id`, so the parent can
    /// message it (`send_to_agent`). Replaces a stale entry for the same run.
    pub fn bind_child(
        &self,
        run_id: u64,
        agent: impl Into<String>,
        session: std::sync::Weak<crate::agent_session::AgentSession>,
    ) {
        let mut live = self
            .data
            .live
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        live.retain(|child| child.run_id != run_id);
        live.push(LiveChild {
            run_id,
            agent: agent.into(),
            backend: LiveBackend::Inline(session),
        });
    }

    /// Register a `pir rpc` process worker's stdin writer so the parent can
    /// steer it exactly like an inline child.
    pub fn bind_process_child(
        &self,
        run_id: u64,
        agent: impl Into<String>,
        sender: tokio::sync::mpsc::UnboundedSender<String>,
    ) {
        let mut live = self
            .data
            .live
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        live.retain(|child| child.run_id != run_id);
        live.push(LiveChild {
            run_id,
            agent: agent.into(),
            backend: LiveBackend::Process(sender),
        });
    }

    /// Drop the live handle for a settled run.
    pub fn unbind_child(&self, run_id: u64) {
        self.data
            .live
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .retain(|child| child.run_id != run_id);
    }

    /// Record one agent-to-agent message on a run's coordination thread.
    ///
    /// `from` is `"parent"` or `"child"`; `kind` is `"steer"` (delivered
    /// before the child's next model request) or `"follow_up"` (delivered once
    /// it would otherwise stop). Repaints so the view switch shows the
    /// exchange as it happens, and caps the thread so a long back-and-forth
    /// cannot grow a run's retained state without bound.
    pub fn note_chat(&self, run_id: u64, from: &str, kind: &str, text: &str) {
        const MAX_CHAT_ENTRIES: usize = 64;
        const MAX_CHAT_CHARS: usize = 4 * 1024;
        let mut runs = self
            .data
            .runs
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let Some(run) = runs.iter_mut().find(|run| run.id == run_id) else {
            return;
        };
        let mut chat = run
            .chat
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        chat.push(serde_json::json!({
            "from": from,
            "kind": kind,
            "text": cap_text(text.to_owned(), MAX_CHAT_CHARS),
        }));
        if chat.len() > MAX_CHAT_ENTRIES {
            let excess = chat.len() - MAX_CHAT_ENTRIES;
            chat.drain(0..excess);
        }
        drop(chat);
        drop(runs);
        self.journal_append(run_id, from, kind, text);
        self.repaint_throttled();
    }

    /// Every still-alive child session, in run order.
    pub fn live_children(&self) -> Vec<LiveChild> {
        let mut live = self
            .data
            .live
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        live.retain(LiveChild::is_alive);
        let mut children = live.clone();
        children.sort_by_key(|child| child.run_id);
        children
    }

    /// Resolve a run id (or an agent name) to a live child. An exact run id
    /// wins; a name match accepts a unique live run of that agent, so a model
    /// that only knows the agent it launched can still reach it.
    pub fn live_child(&self, run_id: Option<u64>, agent: Option<&str>) -> Option<LiveChild> {
        let children = self.live_children();
        if let Some(id) = run_id {
            return children.into_iter().find(|child| child.run_id == id);
        }
        let agent = agent?;
        let mut matching = children.into_iter().filter(|child| child.agent == agent);
        let first = matching.next()?;
        // Ambiguous (two live runs of the same agent): report nothing rather
        // than guess which one the caller meant.
        matching.next().is_none().then_some(first)
    }

    /// Bind the session UI service (called from `SubagentPlugin::on_context`).
    pub fn bind_ui(&self, ui: Option<Arc<dyn UiService>>) {
        *self
            .ui
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = ui;
        *self
            .last_widget_repaint
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = None;
        self.repaint();
    }

    /// Bind the session event bus the progress snapshot is published on
    /// (called from `SubagentPlugin::on_context`). `None` unbinds: a headless
    /// host with no bus still keeps the board for `subagent_run_rows`.
    pub fn bind_events(&self, events: Option<Arc<dyn EventService>>) {
        *self
            .events
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = events;
        // A rebind with live or finished runs must not leave a subscriber
        // (the foreman band/panel) blind until the next board mutation: emit
        // the current rows now. An empty board publishes nothing here.
        let has_runs = !self
            .data
            .runs
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .is_empty();
        if has_runs {
            self.publish_progress();
        }
    }

    /// Publish the whole progress snapshot (`{workers: [...]}`) on
    /// [`SUBAGENTS_PROGRESS_CHANNEL`]. No-op without a bound bus.
    fn publish_progress(&self) {
        let Some(events) = self
            .events
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
        else {
            return;
        };
        let workers = self.data.progress_rows();
        events.emit(
            SUBAGENTS_PROGRESS_CHANNEL,
            serde_json::json!({ "workers": workers }),
        );
    }

    fn ui(&self) -> Option<Arc<dyn UiService>> {
        self.ui
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
    }

    /// Start one task. `mode` is `"single"`, `"parallel"` or `"chain"`.
    pub fn begin(
        &self,
        agent: impl Into<String>,
        task: impl Into<String>,
        mode: &'static str,
        step: Option<usize>,
    ) -> RunHandle {
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        let signal = AbortSignal::new();
        let agent = agent.into();
        let task = cap_text(task.into(), MAX_TASK_CHARS);
        let mut runs = self
            .data
            .runs
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        const MAX_RUNS: usize = 64;
        while runs.len() >= MAX_RUNS {
            let Some(position) = runs.iter().position(|run| run.state != RunState::Running) else {
                break;
            };
            runs.remove(position);
        }
        runs.push(RunEntry {
            id,
            agent: agent.clone(),
            task,
            mode,
            step,
            state: RunState::Running,
            started: Instant::now(),
            finished: None,
            usage: UsageTotals::default(),
            model: None,
            last: "starting…".to_owned(),
            output: String::new(),
            messages: Arc::from([]),
            chat: Mutex::new(Vec::new()),
            error: None,
            signal: signal.clone(),
        });
        drop(runs);
        self.repaint();
        if mode != "parallel" {
            let step_text = step.map(|step| format!(" step {step}")).unwrap_or_default();
            self.notify(
                NotifyLevel::Info,
                format!("Subagent {agent} started ({mode}{step_text})"),
            );
        }
        RunHandle { id, signal }
    }

    /// One start notice for a whole parallel batch. Per-run start notices are
    /// suppressed for `"parallel"` runs so eight children do not flood the
    /// transcript with eight near-identical lines.
    pub fn notify_parallel_started(&self, count: usize) {
        if count == 0 {
            return;
        }
        self.notify(
            NotifyLevel::Info,
            format!("Subagents: {count} started (parallel)"),
        );
    }

    /// Apply one live partial. `result.pending` keeps the run running.
    pub fn update(&self, id: u64, result: &SingleResult) {
        let mut runs = self
            .data
            .runs
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let Some(run) = runs.iter_mut().find(|run| run.id == id) else {
            return;
        };
        run.usage = result.usage;
        run.model = result.model.clone();
        // Settled updates build the full bounded transcript; running partials
        // keep only the latest assistant turn. The agent view can be opened
        // while a child is running, so a partial is a preview, not the final
        // full-view contract — `finish()` writes the complete bounded rows.
        let settled = !result.pending;
        run.messages = Arc::from(if settled {
            result.bounded_messages()
        } else {
            result.bounded_messages_live()
        });
        let output = cap_text(
            super::get_final_output(&result.messages).unwrap_or_default(),
            MAX_OUTPUT_CHARS,
        );
        if !output.is_empty() {
            run.last = cap_text(first_line(&output).to_owned(), MAX_LAST_CHARS);
            run.output = output;
        } else if run.last.is_empty() {
            run.last = "(running…)".to_owned();
        }
        if !result.pending {
            run.state = state_of(result);
            run.finished = Some(Instant::now());
            run.error = result
                .error_message
                .clone()
                .or_else(|| result.stderr.clone())
                .map(|error| cap_text(error, MAX_ERROR_CHARS));
        }
        drop(runs);
        self.repaint_throttled();
    }

    /// Mark one run terminal and notify. Safe to call once per task.
    pub fn finish(&self, id: u64, result: &SingleResult) {
        let mut runs = self
            .data
            .runs
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let Some(run) = runs.iter_mut().find(|run| run.id == id) else {
            return;
        };
        run.usage = result.usage;
        run.model = result.model.clone();
        run.state = state_of(result);
        run.finished = Some(Instant::now());
        // Same bounded transcript the live update kept; a finished run must
        // still serve the full-view switch.
        run.messages = Arc::from(result.bounded_messages());
        run.output = cap_text(
            super::get_final_output(&result.messages).unwrap_or_default(),
            MAX_OUTPUT_CHARS,
        );
        run.last = if run.output.is_empty() {
            run.state.label().to_owned()
        } else {
            cap_text(first_line(&run.output).to_owned(), MAX_LAST_CHARS)
        };
        run.error = result
            .error_message
            .clone()
            .or_else(|| result.stderr.clone())
            .map(|error| cap_text(error, MAX_ERROR_CHARS));
        let elapsed = run
            .finished
            .unwrap_or_else(Instant::now)
            .saturating_duration_since(run.started);
        let agent = run.agent.clone();
        let state = run.state;
        let turns = run.usage.turns;
        let tokens = run
            .usage
            .input
            .saturating_add(run.usage.output)
            .saturating_add(run.usage.cache_read);
        drop(runs);
        self.repaint();
        self.notify(
            match state {
                RunState::Failed => NotifyLevel::Error,
                RunState::Aborted => NotifyLevel::Warning,
                _ => NotifyLevel::Info,
            },
            format!(
                "Subagent {agent} {} in {} · {turns} turns · {} tokens",
                state.label(),
                format_duration(elapsed),
                crate::text::format_tokens(tokens)
            ),
        );
    }

    /// Abort one selected run. Returns `false` for an unknown or terminal id.
    pub fn abort(&self, id: u64) -> bool {
        let mut runs = self
            .data
            .runs
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let Some(run) = runs
            .iter_mut()
            .find(|run| run.id == id && run.state == RunState::Running)
        else {
            return false;
        };
        run.signal.abort();
        run.last = "aborting…".to_owned();
        let agent = run.agent.clone();
        drop(runs);
        self.repaint();
        self.notify(NotifyLevel::Warning, format!("Aborting subagent {agent}…"));
        true
    }

    pub fn snapshots(&self) -> Vec<RunSnapshot> {
        self.data.snapshots()
    }

    pub fn running_count(&self) -> usize {
        self.data
            .runs
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .iter()
            .filter(|run| run.state == RunState::Running)
            .count()
    }

    /// Session teardown: abort live runs, drop the board and retire the
    /// widget. A reused plugin instance starts clean.
    pub fn clear(&self) {
        let mut runs = self
            .data
            .runs
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        for run in runs.iter().filter(|run| run.state == RunState::Running) {
            run.signal.abort();
        }
        runs.clear();
        drop(runs);
        self.publish_progress();
        if let Some(ui) = self.ui() {
            ui.clear_widget(WIDGET_KEY);
        }
    }

    fn notify(&self, level: NotifyLevel, message: String) {
        if let Some(ui) = self.ui() {
            ui.notify(level, &message);
        }
    }

    /// Re-register the compact status widget: the registration is also the
    /// TUI's dirty signal, so every board mutation re-renders the live
    /// running/done summary. The widget paints empty once no run is running
    /// and the last finish is older than [`RECENT_WINDOW`].
    fn repaint(&self) {
        // Progress first and regardless of the UI: a headless host has no
        // widget, but a bus subscriber (the mode host's band/panel) still
        // observes the run list.
        self.publish_progress();
        *self
            .last_publish
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(Instant::now());
        self.repaint_widget();
    }

    /// Register the status widget and stamp the widget clock. [`Self::repaint`]
    /// publishes progress first; the throttled path publishes on its own
    /// cadence and then calls this.
    fn repaint_widget(&self) {
        let Some(ui) = self.ui() else {
            return;
        };
        *self
            .last_widget_repaint
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(Instant::now());
        ui.set_widget(
            WIDGET_KEY,
            Arc::new(SubagentWidget {
                data: Arc::clone(&self.data),
            }),
            WidgetPlacement::BelowEditor,
        );
    }

    /// Partial updates can arrive much faster than the widget needs to
    /// change. Coalesce them; start/finish/abort still call [`Self::repaint`]
    /// directly so state transitions are never delayed.
    fn repaint_throttled(&self) {
        let now = Instant::now();
        // The progress bus has its own clock: a headless host never touches
        // the widget clock, so sharing it published every partial unthrottled
        // there while a UI host dropped bus rows inside each widget window.
        let publish_due = {
            let mut last = self
                .last_publish
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let due = last
                .is_none_or(|last| now.saturating_duration_since(last) >= WIDGET_REPAINT_INTERVAL);
            if due {
                *last = Some(now);
            }
            due
        };
        if publish_due {
            self.publish_progress();
        }
        let last = *self
            .last_widget_repaint
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if last.is_some_and(|last| now.saturating_duration_since(last) < WIDGET_REPAINT_INTERVAL) {
            return;
        }
        self.repaint_widget();
    }

    /// Open the keyboard-selectable overlay. Returns `false` when the session
    /// has no UI.
    pub async fn open_overlay(self: &Arc<Self>) -> bool {
        let Some(ui) = self.ui() else {
            return false;
        };
        let factory = Arc::new(SubagentOverlayFactory {
            activity: Arc::clone(self),
        });
        ui.custom(
            factory,
            DialogOptions::with_timeout(Duration::from_secs(60 * 60)),
        )
        .await
        .is_ok()
    }
}

fn state_of(result: &SingleResult) -> RunState {
    if result.pending {
        return RunState::Running;
    }
    if result
        .stop_reason
        .as_deref()
        .is_some_and(|reason| reason == "aborted")
    {
        return RunState::Aborted;
    }
    if is_failed(result) {
        RunState::Failed
    } else {
        RunState::Done
    }
}

fn first_line(text: &str) -> &str {
    text.lines().next().unwrap_or("")
}

/// Cap one retained string, preserving UTF-8 boundaries and making the
/// truncation visible to the reader.
fn cap_text(text: String, max_chars: usize) -> String {
    if text.chars().count() <= max_chars {
        return text;
    }
    const SUFFIX: &str = "… [truncated]";
    let keep = max_chars.saturating_sub(SUFFIX.chars().count());
    let mut capped: String = text.chars().take(keep).collect();
    capped.push_str(SUFFIX);
    capped
}

fn format_duration(duration: Duration) -> String {
    let seconds = duration.as_secs_f64();
    if seconds < 10.0 {
        format!("{seconds:.1}s")
    } else if seconds < 60.0 {
        format!("{seconds:.0}s")
    } else {
        format!("{}m{:02}s", (seconds as u64) / 60, (seconds as u64) % 60)
    }
}

fn clip(text: &str, width: usize) -> String {
    // Display width, not char count: a CJK agent/task label is twice as wide
    // as it is long, and the char-count clip overflowed the overlay row into
    // the frame's hard width cut.
    pir_builtin_mode::panel::clip(text, width)
}

fn wrap(text: &str, width: usize, max_lines: usize) -> Vec<String> {
    // Display-width wrap with hard-splitting of over-wide tokens (CJK task
    // text has no spaces); the row cap appends `…` when it truncates.
    pir_builtin_mode::panel::wrap_display(text, width, max_lines)
}

struct SubagentWidget {
    data: Arc<ActivityData>,
}

impl WidgetFactory for SubagentWidget {
    fn render(&self, context: &FactoryRenderContext<'_>) -> Vec<String> {
        let snapshots = self.data.snapshots();
        let running = snapshots
            .iter()
            .filter(|snapshot| snapshot.state == RunState::Running)
            .count();
        let recent = snapshots.iter().rev().find(|snapshot| {
            snapshot
                .finished
                .is_some_and(|finished| finished.elapsed() <= RECENT_WINDOW)
        });
        if running == 0 && recent.is_none() {
            return Vec::new();
        }
        let line = if running > 0 {
            let done = snapshots.len().saturating_sub(running);
            format!("Agents · {running} running · {done} done · {SHORTCUT}")
        } else if let Some(snapshot) = recent {
            format!(
                "Agents · {} {} {} · {} · {SHORTCUT}",
                snapshot.state.glyph(),
                snapshot.agent,
                format_duration(snapshot.elapsed),
                snapshot.state.label()
            )
        } else {
            return Vec::new();
        };
        vec![clip(&line, context.width.max(12))]
    }
}

/// Test seam: the retention cap used for task/output/error previews.
#[doc(hidden)]
pub fn cap_text_for_tests(text: &str, max_chars: usize) -> String {
    cap_text(text.to_owned(), max_chars)
}

/// Test seam: render the compact widget without binding a UI service.
#[doc(hidden)]
pub fn widget_lines_for_tests(activity: &SubagentActivity, width: usize) -> Vec<String> {
    SubagentWidget {
        data: Arc::clone(&activity.data),
    }
    .render(&FactoryRenderContext {
        width,
        height: None,
        theme: None,
        footer_data: None,
        request_render: None,
    })
}

/// Test seam: build the overlay component without a UI service.
#[doc(hidden)]
pub fn overlay_component_for_tests(
    activity: Arc<SubagentActivity>,
    done: OverlayDone,
) -> Arc<dyn OverlayComponent> {
    Arc::new(SubagentOverlay {
        activity,
        selected: AtomicUsize::new(0),
        selected_id: Mutex::new(None),
        expanded: AtomicBool::new(false),
        last_live_refresh: Mutex::new(None),
        done,
    })
}

struct SubagentOverlayFactory {
    activity: Arc<SubagentActivity>,
}

impl OverlayComponentFactory for SubagentOverlayFactory {
    fn create(&self, done: OverlayDone) -> Option<Arc<dyn OverlayComponent>> {
        Some(Arc::new(SubagentOverlay {
            activity: Arc::clone(&self.activity),
            selected: AtomicUsize::new(0),
            selected_id: Mutex::new(None),
            expanded: AtomicBool::new(false),
            last_live_refresh: Mutex::new(None),
            done,
        }))
    }
}

struct SubagentOverlay {
    activity: Arc<SubagentActivity>,
    selected: AtomicUsize,
    /// Run id painted under the cursor by the last render. `snapshots()`
    /// re-sorts by id and `begin()` prunes finished runs once the board is
    /// full, so `selected` alone can slide onto a different child between the
    /// frame the user saw and the `x` that follows it.
    selected_id: Mutex<Option<u64>>,
    expanded: AtomicBool,
    /// Throttles the live repaint to a few frames per second: the TUI asks
    /// `live_refresh()` every tick, but an elapsed-time list does not need a
    /// new frame per tick.
    last_live_refresh: Mutex<Option<Instant>>,
    done: OverlayDone,
}

impl SubagentOverlay {
    fn close(&self) {
        (self.done)(JsonValue::Null);
    }

    /// Resolve the cursor against the CURRENT board. The run id painted last
    /// wins while it still exists — pruning shifts every index — and the
    /// stored index (clamped like the renderer) is the fallback. Returns the
    /// index into `snapshots`; callers guard emptiness.
    fn resolve_selected(&self, snapshots: &[RunSnapshot]) -> usize {
        let Some(last) = snapshots.len().checked_sub(1) else {
            return 0;
        };
        let clamped = self.selected.load(Ordering::Relaxed).min(last);
        let painted = *self
            .selected_id
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        match painted {
            Some(id) => snapshots
                .iter()
                .position(|snapshot| snapshot.id == id)
                .unwrap_or(clamped),
            None => clamped,
        }
    }

    /// Store an index and the run id it points at, so the next keypress (and
    /// the renderer) agree on which child the user actually sees selected.
    fn set_selected(&self, snapshots: &[RunSnapshot], index: usize) {
        self.selected.store(index, Ordering::Relaxed);
        *self
            .selected_id
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) =
            snapshots.get(index).map(|snapshot| snapshot.id);
    }
}

impl OverlayComponent for SubagentOverlay {
    fn render(&self, context: &FactoryRenderContext<'_>) -> Vec<String> {
        let width = context.width.max(24);
        let snapshots = self.activity.snapshots();
        let running = snapshots
            .iter()
            .filter(|snapshot| snapshot.state == RunState::Running)
            .count();
        let mut lines = vec![clip(
            &format!(
                "Subagents · {running} running · {} total · ↑/↓ select",
                snapshots.len()
            ),
            width,
        )];
        if snapshots.is_empty() {
            lines.push("No subagent runs in this session.".to_owned());
            lines.push("Esc closes.".to_owned());
            return lines;
        }
        let selected = self.resolve_selected(&snapshots);
        // Pin the index AND the id this frame painted: the next keypress must
        // act on this child even if the board re-sorts or prunes meanwhile.
        self.set_selected(&snapshots, selected);
        for (index, snapshot) in snapshots.iter().enumerate() {
            let marker = if index == selected { "▶" } else { " " };
            let step = snapshot
                .step
                .map(|step| format!(" step {step}"))
                .unwrap_or_default();
            let row = format!(
                "{marker} {} #{} {}{} · {} · {} · {} tok",
                snapshot.state.glyph(),
                snapshot.id,
                snapshot.agent,
                step,
                snapshot.state.label(),
                format_duration(snapshot.elapsed),
                crate::text::format_tokens(snapshot.tokens)
            );
            lines.push(clip(&row, width));
        }
        if self.expanded.load(Ordering::Relaxed) {
            if let Some(snapshot) = snapshots.get(selected) {
                lines.push(String::new());
                lines.push(clip(&format!("#{} {}", snapshot.id, snapshot.agent), width));
                for line in wrap(&format!("task: {}", snapshot.task), width, 6) {
                    lines.push(line);
                }
                if let Some(model) = &snapshot.model {
                    lines.push(clip(&format!("model: {model}"), width));
                }
                let last = if snapshot.last.is_empty() {
                    String::new()
                } else {
                    format!(" · last: {}", snapshot.last)
                };
                lines.push(clip(
                    &format!(
                        "usage: {} turns · {} tokens{last}",
                        snapshot.turns,
                        crate::text::format_tokens(snapshot.tokens)
                    ),
                    width,
                ));
                if let Some(error) = &snapshot.error {
                    for line in wrap(&format!("error: {error}"), width, 4) {
                        lines.push(line);
                    }
                }
                if !snapshot.output.is_empty() {
                    // The conversation itself is the full-screen view's job
                    // (`ctrl+shift+s`); repeating an 8 KB preview here would
                    // duplicate it in a second, worse renderer. Only the
                    // first line stays as a status glimpse.
                    for line in wrap(&format!("last: {}", snapshot.last), width, 2) {
                        lines.push(line);
                    }
                }
            }
        }
        lines.push(String::new());
        lines.push(
            "↑/↓ select · enter details · x abort · esc close · ctrl+shift+s view"
                .chars()
                .take(width)
                .collect(),
        );
        lines
    }

    fn handle_input(&self, data: &str) {
        match data {
            "\u{1b}[A" | "\u{1b}OA" => {
                let snapshots = self.activity.snapshots();
                if !snapshots.is_empty() {
                    let current = self.resolve_selected(&snapshots);
                    self.set_selected(&snapshots, current.saturating_sub(1));
                }
            }
            "\u{1b}[B" | "\u{1b}OB" => {
                let snapshots = self.activity.snapshots();
                if !snapshots.is_empty() {
                    let current = self.resolve_selected(&snapshots);
                    self.set_selected(&snapshots, (current + 1).min(snapshots.len() - 1));
                }
            }
            "\r" | "\n" => {
                let expanded = self.expanded.load(Ordering::Relaxed);
                self.expanded.store(!expanded, Ordering::Relaxed);
            }
            "x" | "X" => {
                let snapshots = self.activity.snapshots();
                if snapshots.is_empty() {
                    return;
                }
                let selected = self.resolve_selected(&snapshots);
                let Some(snapshot) = snapshots.get(selected) else {
                    return;
                };
                // The resolved index is the child the user last SAW selected
                // (`selected_id`), not merely a clamped offset: `snapshots()`
                // re-sorts by id, and `begin()` prunes finished runs once the
                // board is full — either one slides a bare index onto a
                // different child between paint and keypress.
                self.activity.abort(snapshot.id);
            }
            "\u{1b}" | "q" | "Q" => self.close(),
            _ => {}
        }
    }

    /// Live elapsed/turn counters change without a keypress. The TUI asks on
    /// every tick; throttle to ~4 Hz so the shared frame cache is not rebuilt
    /// for a timer that only needs second-level precision.
    fn live_refresh(&self) -> bool {
        let now = Instant::now();
        let mut last = self
            .last_live_refresh
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if last.is_none_or(|last| now.saturating_duration_since(last) >= Duration::from_millis(250))
        {
            *last = Some(now);
            true
        } else {
            false
        }
    }
}
