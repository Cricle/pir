//! The [`Agent`] handle: the embeddable agent object SDK consumers hold.

use std::future::Future;
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use futures_util::Stream;

use crate::agent::agent_loop::{AgentEvent, EventHandler};
use crate::agent_session::{AgentSession, ClearedQueue, ContextUsage, SessionEvent, SessionStats};
use crate::config::settings::{FollowUpMode, SteeringMode};
use crate::session_manager::{FileEntry, SessionManager, StoredMessage};
use pir_ai_types::{ContentBlock, ImageContent, Usage};

use super::error::SdkError;
use super::event::{SdkEvent, SharedSink};
use super::outcome::AgentOutcome;

/// Default capacity of the single bounded event channel behind a streaming
/// run. Sized far above any realistic event burst, so a healthy consumer
/// never causes drops; a lagging consumer loses events instead of blocking
/// the agent loop. Configurable per agent with
/// [`Agent::set_event_channel_capacity`].
pub(crate) const EVENT_CHANNEL_CAPACITY: usize = 1024;

/// Stack budget for the OS thread hosting one SDK streaming prompt run.
///
/// The run drives the full `AgentSession` (agent loop, provider request
/// assembly, MCP tool calls). `tokio::spawn` would run it on a runtime worker
/// with the platform default (2 MiB on Windows) — the same budget that
/// overflowed `pir-tui-worker`. Tokio has no per-task stack-size knob, so the
/// run gets a dedicated thread with its own current-thread runtime. Public so
/// the MCP stack regression test can pin it.
pub const SDK_AGENT_TASK_STACK_BYTES: usize = 16 * 1024 * 1024;

/// One-shot failure action for [`spawn_agent_task`].
type AgentTaskFailure = Box<dyn FnOnce() + Send>;

/// Spawn one agent prompt future on a dedicated 16 MiB-stack thread.
///
/// `on_failure` runs when the future can never be polled — the thread could
/// not be spawned, or its runtime could not be built. The streaming path uses
/// it to deliver the documented terminal pair, which the future itself would
/// otherwise never send (an unpolled async block constructs none of its
/// guards).
fn spawn_agent_task(
    future: impl Future<Output = ()> + Send + 'static,
    on_failure: impl FnOnce() + Send + 'static,
) {
    // The failure action can fire from either place (a failed `spawn` on this
    // thread, or a failed runtime build on the task thread), never both:
    // the slot makes it one-shot and lets both paths own it.
    let on_failure: Arc<Mutex<Option<AgentTaskFailure>>> =
        Arc::new(Mutex::new(Some(Box::new(on_failure))));
    let take_failure = {
        let on_failure = Arc::clone(&on_failure);
        move || {
            if let Some(action) = on_failure
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .take()
            {
                action();
            }
        }
    };
    let task_failure = take_failure.clone();
    let spawned = std::thread::Builder::new()
        .name("pir-sdk-agent".to_owned())
        .stack_size(SDK_AGENT_TASK_STACK_BYTES)
        .spawn(move || {
            match tokio::runtime::Builder::new_current_thread()
                .max_blocking_threads(crate::env_daemon::tokio_max_blocking_threads())
                .enable_all()
                .build()
            {
                Ok(runtime) => runtime.block_on(future),
                Err(error) => {
                    // The task owns the event sink; dropping it closes the
                    // stream, so a consumer cannot hang waiting for events.
                    tracing::error!(%error, "sdk agent runtime failed");
                    task_failure();
                }
            }
        });
    if let Err(error) = spawned {
        tracing::error!(%error, "sdk agent thread failed");
        take_failure();
    }
}

/// Run one NON-streaming prompt future on the same dedicated 16 MiB-stack
/// thread [`spawn_agent_task`] uses, returning its result to the caller.
///
/// [`Agent::prompt`] used to poll the session state machine on the CALLER's
/// stack. The future is boxed, so *constructing* it is cheap, but polling it
/// in an unoptimized build still nests the whole loop provider
/// request/tool path — which exceeds the 2 MiB Windows main-thread stack and
/// forced every embedder (and every example, through `run_big_stack`) to
/// provide a large stack themselves. Running it here makes the API safe on any
/// caller stack, exactly like the streaming path already was.
///
/// Persistent large-stack runtime for non-streaming SDK prompts.
///
/// Background tool calls (`background: true`) are detached onto
/// `Handle::current()`. If each prompt used a throw-away runtime that was
/// dropped when the prompt returned, those tasks would be killed before they
/// could deliver `BackgroundToolEnd` — a regression against the old behaviour
/// where the prompt ran on the caller's long-lived runtime. One runtime for
/// the whole process keeps detached calls alive across prompts, while still
/// giving every prompt the 16 MiB stack it needs.
static AGENT_WORKER_RUNTIME: std::sync::OnceLock<tokio::runtime::Runtime> =
    std::sync::OnceLock::new();

fn agent_worker_runtime() -> &'static tokio::runtime::Runtime {
    AGENT_WORKER_RUNTIME.get_or_init(|| {
        tokio::runtime::Builder::new_multi_thread()
            .worker_threads(1)
            .thread_name("pir-sdk-agent")
            .thread_stack_size(SDK_AGENT_TASK_STACK_BYTES)
            .max_blocking_threads(crate::env_daemon::tokio_max_blocking_threads())
            .enable_all()
            .build()
            .unwrap_or_else(|error| panic!("cannot build the SDK agent worker runtime: {error}"))
    })
}

async fn run_on_agent_worker<T>(
    future: impl Future<Output = T> + Send + 'static,
) -> Result<T, SdkError>
where
    T: Send + 'static,
{
    let (sender, receiver) = tokio::sync::oneshot::channel();
    agent_worker_runtime().spawn(async move {
        let _ = sender.send(future.await);
    });
    receiver.await.map_err(|_| {
        SdkError::Other("the SDK agent worker exited without producing a result".to_owned())
    })
}

/// Push one SDK event onto the run's stream, if one is attached.
///
/// [`None`] means this is a NON-streaming run ([`Agent::prompt`]): it has no
/// stream of its own and must never forward into the shared sink, which may
/// belong to a different (possibly already-rejected) stream that attached
/// while this run was in flight (P2-M). The bridge plugin covers the
/// `tool_execution_update` half on its own.
///
/// The push is a non-blocking `try_send`: a full channel drops the event
/// (documented on [`super::event::push_to_sink_lazy`] and [`SdkEvent`]); the
/// run never blocks on a slow consumer.
///
/// The sender is WEAK on purpose: the loop hands the event handler to tool
/// contexts (`LoopOptions::events` -> `on_update`), and a detached
/// (`background: true`) call keeps that context alive past the prompt. A
/// strong clone there would keep the stream's channel open after
/// `AgentSettled`, so a consumer collecting the stream would hang until the
/// background call finished. The run's own senders (guard, terminal
/// delivery) hold the channel open while it matters; once the streaming
/// task exits, the channel closes even if a tool still owns the handler.
fn forward_stream_event(
    event_tx: &Option<tokio::sync::mpsc::WeakSender<SdkEvent>>,
    event: SdkEvent,
) {
    if let Some(sender) = event_tx
        .as_ref()
        .and_then(tokio::sync::mpsc::WeakSender::upgrade)
    {
        let _ = sender.try_send(event);
    }
}

/// Shared predicate selecting which [`SdkEvent`]s a streaming run forwards
/// ([`Agent::prompt_stream_with`]). Cloned into the per-run event handler.
pub(crate) type EventFilter = Arc<dyn Fn(&SdkEvent) -> bool + Send + Sync>;

/// Shared accept-all filter for the non-streaming run path. `Agent::prompt`
/// never applies a filter (its handler returns before the filter runs), so it
/// reuses one lazily-initialized closure instead of allocating a fresh
/// `Arc` per prompt.
static ACCEPT_ALL_EVENTS: std::sync::LazyLock<EventFilter> =
    std::sync::LazyLock::new(|| Arc::new(|_: &SdkEvent| true));

/// How long [`Agent::shutdown`] waits for an in-flight run to settle after
/// aborting before giving up with an error (a run wedged in a tool that
/// ignores the abort signal must not hang teardown forever).
const SHUTDOWN_SETTLE_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(2);

/// A cheap-cloneable handle to a running agent.
///
/// Cloning shares the same underlying session; all methods take `&self`, so
/// one agent can be driven from many tasks concurrently (prompt runs are
/// serialized by the session itself — a second `prompt` while one is in
/// flight fails with [`SdkError::Other`]; queue work with
/// [`Agent::steer`]/[`Agent::follow_up`] instead).
///
/// Dropping the last handle performs no async work and never touches a Tokio
/// runtime: `Drop` is safe after the runtime has been shut down. Use
/// [`Agent::shutdown`] for the explicit graceful path (abort, settle, plugin
/// `on_shutdown` hooks).
#[derive(Clone)]
pub struct Agent {
    pub(crate) inner: Arc<AgentInner>,
}

impl std::fmt::Debug for Agent {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("Agent")
            .field("model", &self.model())
            .field("streaming", &self.is_streaming())
            .field("session_path", &self.session_path())
            .finish()
    }
}

/// Signed display offset over an [`AgentSession`]'s monotonic turn/token
/// counters.
///
/// The facade's counters accumulate across the whole `AgentSession` lifetime
/// and cannot be reset from the SDK. After a storage switch the SDK therefore
/// records the difference between the live counters and the totals that
/// belong to the CURRENT session, so [`Agent::usage_totals`] keeps reporting
/// per-session numbers (zero after `new_session`/`reset`, the loaded history
/// after `attach_session`/`continue_session`).
#[derive(Debug, Clone, Copy, Default)]
struct UsageOffset {
    turns: i128,
    tokens: i128,
}

pub(crate) struct AgentInner {
    /// The headless session facade doing the work.
    pub session: Arc<AgentSession>,
    /// Live streaming sink slot (owned by the in-flight `prompt_stream`).
    /// The SAME slot is handed to the bridge plugin at construction, so
    /// `tool_execution_update` payloads ride this run's stream.
    pub sink: SharedSink,
    /// Admission flag for the ONE per-agent streaming slot. `true` from the
    /// synchronous `prompt_stream*` call until its session run has settled
    /// (the terminal events may still be in flight to a slow or non-polling
    /// consumer). A concurrent stream is rejected BEFORE it can attach (or
    /// steal) the sink or race a session prompt, so the winner's bridge events
    /// always belong to the winner's stream.
    pub stream_active: AtomicBool,
    /// Monotonic id of the last admitted streaming run. A [`StreamRunGuard`]
    /// remembers the generation it was created with and clears `stream_active`
    /// only while that generation is still current, so an older run's teardown
    /// can never release (or detach) a newer run's slot.
    pub stream_generation: AtomicU64,
    /// Capacity of the bounded event channel used by streaming runs.
    /// Defaults to [`EVENT_CHANNEL_CAPACITY`]; read at stream start so a
    /// change applies to the next run.
    pub event_channel_capacity: AtomicUsize,
    /// Whether the internal session-event bridge has been installed on the
    /// session. Installed lazily by the FIRST streaming run: a non-streaming
    /// ([`Agent::prompt`]) agent has no stream to mirror onto, and holding a
    /// permanent session-event subscriber made the session's
    /// `has_session_event_subscribers()` gate permanently true, which forces
    /// every transcript append to materialize a wire `entry_appended` payload
    /// for nobody. One-way: once a stream has run, the subscription lives for
    /// the session's lifetime (there is no unsubscribe handle).
    pub session_bridge_installed: AtomicBool,
    /// Set by [`Agent::shutdown`]; post-shutdown prompts are rejected.
    pub shut_down: AtomicBool,
    /// The agent's working directory (new sessions are stamped with it).
    pub cwd: PathBuf,
    /// The agent's OWN config directory (D2): the builder's `.agent_dir(..)`
    /// when supplied, else the process environment resolved once at build.
    /// Every session-scoped settings/auth/sessions-root read of this agent
    /// goes through it, so two agents built around different directories in
    /// one process never share one directory's state.
    pub agent_dir: PathBuf,
    /// Directory fresh session files are created in, when the agent has
    /// session storage ([`Agent::new_session`]). `None` for
    /// [`SessionMode::None`](crate::sdk::SessionMode::None) agents.
    ///
    /// Build-bound (D9): resolved once from the agent's directory (or the
    /// explicit [`SessionMode::Dir`](crate::sdk::SessionMode::Dir) /
    /// [`SessionMode::Existing`](crate::sdk::SessionMode::Existing) path) and
    /// never re-resolved from the environment afterwards; see
    /// [`Agent::session_dir`].
    pub session_dir: Option<PathBuf>,
    /// Display offset over the session's live `turns`/`tokens` counters (see
    /// [`UsageOffset`]).
    usage_offset: Mutex<UsageOffset>,
    /// Whether the model was explicitly chosen (a builder model setup shape
    /// or [`Agent::set_model`]). An attached session's recorded model then
    /// does not override it.
    model_pinned: AtomicBool,
    /// Whether the thinking level was explicitly chosen (builder
    /// [`crate::sdk::AgentBuilder::thinking_level`] or
    /// [`Agent::set_thinking_level`]). An attached session's recorded level
    /// then does not override it.
    thinking_pinned: AtomicBool,
    /// Provider the configured API key belongs to, when it came from the
    /// environment for one provider. Restoring a session model from another
    /// provider would send that key to the wrong endpoint, so the model
    /// restore is skipped for such a cross-provider attach.
    api_key_provider: Option<String>,
}

/// RAII owner of one streaming slot: detaches the bridge sink and releases
/// the per-agent admission flag when the streaming task ends, including on
/// cancellation/panic. Detach runs FIRST so a newly admitted stream can never
/// observe the old sender.
struct StreamRunGuard {
    inner: Arc<AgentInner>,
    /// The generation this run was admitted with. Generations are unique per
    /// admitted stream, so an older guard can tell that the slot no longer
    /// belongs to it.
    generation: u64,
    /// This run's own event sender. The shared sink is detached only when it
    /// still holds THIS channel (`Sender::same_channel`); a later stream that
    /// attached after this one settled keeps its sink.
    sender: tokio::sync::mpsc::Sender<SdkEvent>,
    /// Set by [`StreamRunGuard::release_admission`]. Once this run has
    /// released its admission, a newer stream may have claimed the slot even
    /// before the generation bump is visible here, so `Drop` must not clear
    /// `stream_active` again.
    admission_released: AtomicBool,
}

impl StreamRunGuard {
    /// Whether the shared streaming slot still belongs to this run.
    fn owns_generation(&self) -> bool {
        self.inner.stream_generation.load(Ordering::SeqCst) == self.generation
    }

    /// Release the per-agent streaming admission WITHOUT detaching the sink.
    ///
    /// Called once the session run has settled and BEFORE the terminal events
    /// are delivered: those sends use backpressure, so a consumer that keeps
    /// the stream open but stops polling must not hold the agent's streaming
    /// slot forever. The caller normally detaches the sink right after
    /// ([`StreamRunGuard::detach_sink`]) and `Drop` is the safety net, so this
    /// run's bridge events still belong to this stream only until then.
    /// Idempotent with `Drop`, and a no-op once a NEWER stream has been
    /// admitted: releasing the new run's admission here would let a third
    /// stream into a still-running slot.
    fn release_admission(&self) {
        if self.owns_generation() {
            self.admission_released.store(true, Ordering::SeqCst);
            self.inner.stream_active.store(false, Ordering::SeqCst);
        }
    }

    /// Detach this run's sink so no further bridge push can reach its stream.
    ///
    /// Runs at the settle boundary, before the terminal sends: a detached
    /// (`background: true`) tool still holding the loop's event handler (and
    /// the plugin fan-out) must not enqueue an update after `AgentSettled`.
    /// `Sender::same_channel` keeps a newer stream's sink untouched, and
    /// calling it from `Drop` too is a no-op.
    fn detach_sink(&self) {
        let mut sink = self
            .inner
            .sink
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if sink
            .sender
            .as_ref()
            .is_some_and(|sender| sender.same_channel(&self.sender))
        {
            sink.sender = None;
            sink.loop_tool_updates.clear();
        }
    }
}

impl Drop for StreamRunGuard {
    fn drop(&mut self) {
        // Detach FIRST so a newly admitted stream can never observe the old
        // sender.
        self.detach_sink();
        // An admission this guard already released belongs to whoever claimed
        // the slot next; clearing it here would race a new stream that has
        // won `stream_active` but not yet published its generation.
        if !self.admission_released.load(Ordering::SeqCst) && self.owns_generation() {
            self.inner.stream_active.store(false, Ordering::SeqCst);
        }
    }
}

/// Construction parameters for [`Agent::new`] (the builder's assembly step).
///
/// A purpose-named struct instead of the previous nine positional arguments:
/// every field is named at the call site, so adjacent same-typed parameters
/// cannot be transposed. `pub(crate)` — [`super::AgentBuilder::build`] is the
/// only caller.
pub(crate) struct AgentInit {
    /// The headless session facade doing the work.
    pub session: Arc<AgentSession>,
    /// The shared streaming sink slot (see [`AgentInner::sink`]).
    pub sink: SharedSink,
    /// The agent's working directory (new sessions are stamped with it).
    pub cwd: PathBuf,
    /// Directory fresh session files are created in; `None` for
    /// [`SessionMode::None`](crate::sdk::SessionMode::None) agents.
    pub session_dir: Option<PathBuf>,
    /// The agent's OWN config directory (D2).
    pub agent_dir: PathBuf,
    /// Whether the model was explicitly chosen (see [`AgentInner`]).
    pub model_pinned: bool,
    /// Whether the thinking level was explicitly chosen (see [`AgentInner`]).
    pub thinking_pinned: bool,
    /// Usage totals of an attached session's loaded history (zero for a fresh
    /// session).
    pub initial_usage: UsageSnapshot,
    /// Provider the configured API key belongs to, when it came from the
    /// environment for one provider (see [`AgentInner`]).
    pub api_key_provider: Option<String>,
}

impl Agent {
    pub(crate) fn new(init: AgentInit) -> Self {
        let AgentInit {
            session,
            sink,
            cwd,
            session_dir,
            agent_dir,
            model_pinned,
            thinking_pinned,
            initial_usage,
            api_key_provider,
        } = init;
        let state = session.state();
        // Session-level events (queue/compaction/entry/session-info/retry/
        // bash/background completion) are emitted outside the agent-loop event
        // enum. The bridge that mirrors them onto the active prompt stream is
        // installed on FIRST stream use (`ensure_session_event_bridge`): a
        // permanent subscriber at build time would make the session's
        // `entry_appended` payload gate always materialize the wire entry,
        // even for `Agent::prompt` runs that have no stream at all.
        Self {
            inner: Arc::new(AgentInner {
                session,
                sink,
                stream_active: AtomicBool::new(false),
                stream_generation: AtomicU64::new(0),
                event_channel_capacity: AtomicUsize::new(EVENT_CHANNEL_CAPACITY),
                session_bridge_installed: AtomicBool::new(false),
                shut_down: AtomicBool::new(false),
                cwd,
                agent_dir,
                session_dir,
                usage_offset: Mutex::new(UsageOffset {
                    turns: initial_usage.turns as i128 - state.turns as i128,
                    tokens: initial_usage.total_tokens as i128 - state.tokens as i128,
                }),
                model_pinned: AtomicBool::new(model_pinned),
                thinking_pinned: AtomicBool::new(thinking_pinned),
                api_key_provider,
            }),
        }
    }

    /// Run one user prompt through the agent loop and wait for the outcome.
    ///
    /// No [`SdkEvent`] stream is exposed on this path; use
    /// [`Agent::prompt_stream`] when you need one. Aborted runs return the
    /// partial outcome with [`AgentOutcome::aborted`] set; an abort before
    /// any assistant text was produced yields [`SdkError::Aborted`].
    ///
    /// The run executes on the SDK's dedicated large-stack worker (the same
    /// one [`Agent::prompt_stream`] uses), so the caller's own stack size is
    /// irrelevant — no `run_big_stack`-style wrapper is needed, even in
    /// unoptimized Windows builds.
    ///
    /// Dropping the returned future does NOT cancel the run: the run is
    /// already owned by the worker, and only [`Agent::abort`] stops it. The
    /// session therefore stays busy (`is_streaming()` true) and a later
    /// prompt is rejected until the run settles on its own; pair a dropped
    /// prompt with `abort()` when the caller will not wait for the answer.
    ///
    /// # Examples
    ///
    /// ```no_run
    /// # async fn example() -> Result<(), pir_core::sdk::SdkError> {
    /// use pir_core::sdk::{Agent, AgentBuilder};
    ///
    /// let agent = AgentBuilder::new()
    ///     .endpoint(pir_core::sdk::Endpoint::new(
    ///         "https://api.example.com/v1",
    ///         pir_core::sdk::ApiKind::OpenAiCompletions,
    ///         "my-model",
    ///     ))
    ///     .api_key("sk-...")
    ///     .hermetic()
    ///     .build()
    ///     .await?;
    /// let outcome = agent.prompt("Summarize this repository.").await?;
    /// println!("{}", outcome.message_text().unwrap_or_default());
    /// # Ok(())
    /// # }
    /// ```
    pub fn prompt(
        &self,
        text: impl Into<String>,
    ) -> impl Future<Output = Result<AgentOutcome, SdkError>> + Send + '_ {
        self.prompt_boxed(text)
    }

    /// [`Agent::prompt`] with an explicitly boxed future.
    ///
    /// The returned value is a boxed future holding a few pointers: constructing
    /// it is cheap on any stack, and the run itself happens on the SDK's
    /// dedicated worker (see [`Agent::prompt`]).
    pub fn prompt_boxed(
        &self,
        text: impl Into<String>,
    ) -> Pin<Box<dyn Future<Output = Result<AgentOutcome, SdkError>> + Send + '_>> {
        self.run_prompt(text.into(), Vec::new())
    }

    /// One user prompt, one text answer: [`Agent::prompt`] plus the terminal
    /// message's text.
    ///
    /// Returns an empty string when the terminal message carries no text
    /// (tool-only or error stops) — inspect [`Agent::prompt`]'s outcome when
    /// that distinction matters.
    ///
    /// # Examples
    ///
    /// ```no_run
    /// # async fn example() -> Result<(), pir_core::sdk::SdkError> {
    /// # let agent: pir_core::sdk::Agent = unimplemented!();
    /// let answer = agent.ask("What is 2 + 2?").await?;
    /// println!("{answer}");
    /// # Ok(())
    /// # }
    /// ```
    pub async fn ask(&self, text: impl Into<String>) -> Result<String, SdkError> {
        let outcome = self.prompt(text).await?;
        Ok(outcome.message_text().unwrap_or_default())
    }

    /// Like [`Agent::prompt`], with image attachments: the images become
    /// image content blocks appended to the starting user message (text
    /// first, then the images in order), so the provider receives one user
    /// message whose content is `[text, image, ...]`.
    ///
    /// The images ride the session's normal prompt path
    /// ([`AgentSession::prompt_with_images`]): the `input` extension event
    /// sees them and may rewrite them, and the same handler/outcome capture as
    /// [`Agent::prompt`] applies. Passing an empty vector is equivalent to
    /// [`Agent::prompt`].
    ///
    /// # Examples
    ///
    /// ```no_run
    /// # async fn example() -> Result<(), pir_core::sdk::SdkError> {
    /// use pir_core::ai::types::ImageContent;
    /// use pir_core::sdk::AgentBuilder;
    ///
    /// # let agent = AgentBuilder::new().no_session().build().await?;
    /// let image = ImageContent {
    ///     data: "iVBORw0KGgo=".to_owned(),
    ///     mime_type: "image/png".to_owned(),
    /// };
    /// let outcome = agent.prompt_with_images("What is in this image?", vec![image]).await?;
    /// println!("{}", outcome.message_text().unwrap_or_default());
    /// # Ok(())
    /// # }
    /// ```
    pub fn prompt_with_images(
        &self,
        text: impl Into<String>,
        images: Vec<ImageContent>,
    ) -> impl Future<Output = Result<AgentOutcome, SdkError>> + Send + '_ {
        self.run_prompt(text.into(), images)
    }

    /// Shared prompt path: one user message (text + optional images) through
    /// the session, with the SDK event handler capturing the run outcome.
    ///
    /// Returns an ALREADY-BOXED future. The box is a few pointers — cheap to
    /// construct on any stack — and the run itself is polled on the SDK's
    /// dedicated large-stack worker (see [`run_on_agent_worker`]), so a caller
    /// never needs its own big-stack wrapper.
    fn run_prompt(
        &self,
        text: String,
        images: Vec<ImageContent>,
    ) -> Pin<Box<dyn Future<Output = Result<AgentOutcome, SdkError>> + Send + '_>> {
        let agent = self.clone();
        Box::pin(async move {
            run_on_agent_worker(async move { agent.run_prompt_inner(text, images).await }).await?
        })
    }

    /// The actual run, executed on the SDK worker thread.
    async fn run_prompt_inner(
        self,
        text: String,
        images: Vec<ImageContent>,
    ) -> Result<AgentOutcome, SdkError> {
        if self.inner.shut_down.load(Ordering::SeqCst) {
            return Err(SdkError::Other("agent has been shut down".to_owned()));
        }
        let outcome_slot: Arc<Mutex<Option<AgentOutcome>>> = Arc::new(Mutex::new(None));
        let settled_aborted = Arc::new(AtomicBool::new(false));
        let handler = self.event_handler(
            Arc::clone(&outcome_slot),
            settled_aborted,
            None,
            // A non-streaming run has no stream to close.
            Arc::new(AtomicBool::new(true)),
            Arc::clone(&*ACCEPT_ALL_EVENTS),
            true,
        );
        let terminal = if images.is_empty() {
            Box::pin(self.inner.session.prompt(text.as_str(), handler))
                .await
                .map_err(SdkError::from_session_boundary)?
        } else {
            let images = images.into_iter().map(ContentBlock::Image).collect();
            Box::pin(
                self.inner
                    .session
                    .prompt_with_images(text.as_str(), images, handler),
            )
            .await
            .map_err(SdkError::from_session_boundary)?
        };
        let captured = outcome_slot
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .take();
        let outcome = match captured {
            Some(outcome) => outcome,
            // Defensive: a run that returned a terminal message without an
            // `AgentEnd` event (should not happen; kept total).
            None => AgentOutcome::from_terminal(terminal),
        };
        if outcome.aborted && outcome.message_text().is_none() {
            return Err(SdkError::Aborted);
        }
        Ok(outcome)
    }

    /// Run one user prompt, streaming typed [`SdkEvent`]s as the run
    /// progresses.
    ///
    /// Events flow through one bounded async channel (default capacity
    /// 1024, configurable with [`Agent::set_event_channel_capacity`]).
    /// Intermediate-event delivery is best-effort: pushing an event never
    /// blocks the agent loop, and when a slow consumer has filled the channel
    /// the event is dropped (the run keeps going). The terminal
    /// [`SdkEvent::AgentSettled`] (and [`SdkEvent::AgentOutcome`] on the
    /// outcome-carrying variant) is sent with backpressure after the whole
    /// prompt run settles, so it is not dropped. The stream ends because the
    /// sender closes. Dropping the stream detaches the observer (the run
    /// itself keeps going; use [`Agent::abort`] to stop it). The final event
    /// is always [`SdkEvent::AgentSettled`] unless the receiver was dropped
    /// first.
    ///
    /// A detached (`background: true`) tool call outlives the prompt but NOT
    /// its stream: once this run settles the observer detaches, so the
    /// background completion (and any update it emits afterwards) never
    /// enters this stream. Observe it through [`Agent::on_session_event`]'s
    /// [`SdkEvent::BackgroundToolEnd`], which also carries the real result.
    ///
    /// One prompt stream may be active per agent RUN: admission covers the
    /// run, not the consumer's reading of it. It is released as soon as the
    /// run settles, before the terminal events are delivered, so a caller that
    /// stops polling an old stream cannot block the next call (the old stream
    /// still delivers its terminal events when drained). A concurrent call
    /// DURING a run is rejected before it can attach the shared event sink:
    /// its stream yields [`SdkEvent::PromptRejected`] followed by
    /// [`SdkEvent::AgentSettled`], while the in-flight run's stream is
    /// untouched.
    ///
    /// This path yields events only; it does not capture an
    /// [`AgentOutcome`](crate::sdk::AgentOutcome), so it also skips the
    /// settlement clone of the terminal message and tool results. Use
    /// [`Agent::prompt_stream_with_outcome`] when the terminal outcome must
    /// ride the stream, [`Agent::prompt`] for a non-streaming run,
    /// [`SdkEvent::MessageEnd`] for each completed assistant message,
    /// [`SdkEvent::ToolExecutionUpdate`] for tool-defined partial output, and
    /// [`Agent::usage_totals`] after settlement for totals.
    ///
    /// # Examples
    ///
    /// ```no_run
    /// # async fn example() -> Result<(), pir_core::sdk::SdkError> {
    /// use futures_util::StreamExt;
    /// use pir_core::sdk::{Agent, AgentBuilder, SdkEvent};
    ///
    /// let agent = AgentBuilder::new()
    ///     .endpoint(pir_core::sdk::Endpoint::new(
    ///         "https://api.example.com/v1",
    ///         pir_core::sdk::ApiKind::AnthropicMessages,
    ///         "my-model",
    ///     ))
    ///     .api_key("sk-...")
    ///     .no_session()
    ///     .build()
    ///     .await?;
    /// let mut events = agent.prompt_stream("Write a haiku about Rust.");
    /// while let Some(event) = events.next().await {
    ///     if let SdkEvent::MessageUpdate { delta, .. } = event {
    ///         print!("{delta}");
    ///     }
    /// }
    /// # Ok(())
    /// # }
    /// ```
    pub fn prompt_stream(&self, text: impl Into<String>) -> EventStream {
        self.prompt_stream_with(text, |_| true)
    }

    /// Like [`Agent::prompt_stream`], with a caller-supplied event filter:
    /// events for which `filter` returns `false` are dropped at the per-run
    /// event handler and never reach the returned stream (upstream
    /// `promptStream` option `filter`-style pre-filtering). `filter` runs on
    /// the loop thread — keep it cheap and non-blocking. The filtered stream
    /// still captures no [`AgentOutcome`](crate::sdk::AgentOutcome); see
    /// [`Agent::prompt_stream`] for the available substitutes and
    /// [`Agent::prompt_stream_with_outcome`] for the outcome-carrying
    /// variant.
    ///
    /// Not filtered: the terminal events
    /// ([`SdkEvent::AgentSettled`], [`SdkEvent::PromptRejected`], and
    /// [`SdkEvent::AgentOutcome`]), `tool_execution_update` payloads pushed by
    /// the live bridge plugin while a run is attached (they bypass the loop's
    /// event handler), and the SESSION-level projections the agent's session
    /// subscription pushes onto the same sink (`QueueUpdate`,
    /// `CompactionStart`/`CompactionEnd`, `EntryAppended`,
    /// `SessionInfoChanged`, `ThinkingLevelChanged`, `BashExecutionUpdate`,
    /// `AutoRetryStart`/`AutoRetryEnd`,
    /// `SummarizationRetryScheduled`/`SummarizationRetryAttemptStart`/
    /// `SummarizationRetryFinished`, `BackgroundToolEnd`) — those are emitted
    /// outside the agent loop. The stream always ends with its terminal event
    /// pair even when the filter drops every loop event.
    ///
    /// # Examples
    ///
    /// ```no_run
    /// # async fn example() -> Result<(), pir_core::sdk::SdkError> {
    /// use futures_util::StreamExt;
    /// use pir_core::sdk::{Agent, AgentBuilder, SdkEvent};
    ///
    /// # let agent: Agent = AgentBuilder::new()
    /// #     .no_session()
    /// #     .build()
    /// #     .await?;
    /// // Stream only the tool lifecycle, dropping streaming text deltas.
    /// let mut events = agent.prompt_stream_with("List files.", |event| {
    ///     !matches!(event, SdkEvent::MessageUpdate { .. })
    /// });
    /// while let Some(event) = events.next().await {
    ///     if let SdkEvent::ToolExecutionEnd { tool_name, .. } = event {
    ///         println!("finished: {tool_name}");
    ///     }
    /// }
    /// # Ok(())
    /// # }
    /// ```
    pub fn prompt_stream_with<F>(&self, text: impl Into<String>, filter: F) -> EventStream
    where
        F: Fn(&SdkEvent) -> bool + Send + Sync + 'static,
    {
        self.prompt_stream_with_content(text.into(), Vec::new(), filter, false)
    }

    /// Like [`Agent::prompt_stream`], but the stream also carries the complete
    /// terminal [`AgentOutcome`] as [`SdkEvent::AgentOutcome`], emitted
    /// immediately before the final [`SdkEvent::AgentSettled`].
    ///
    /// This is the streaming counterpart of [`Agent::prompt`]: it exposes the
    /// terminal message, the run's tool-result messages, usage, turn count
    /// and the aborted flag without requiring a second run. The outcome is
    /// captured (and its terminal message/tool results cloned) only for this
    /// method; [`Agent::prompt_stream`] skips that work.
    ///
    /// # Examples
    ///
    /// ```no_run
    /// # async fn example() -> Result<(), pir_core::sdk::SdkError> {
    /// use futures_util::StreamExt;
    /// use pir_core::sdk::{AgentBuilder, SdkEvent};
    ///
    /// # let agent: pir_core::sdk::Agent = AgentBuilder::new().no_session().build().await?;
    /// let mut events = agent.prompt_stream_with_outcome("Summarize this repo.");
    /// while let Some(event) = events.next().await {
    ///     if let SdkEvent::AgentOutcome(outcome) = event {
    ///         println!("{}", outcome.message_text().unwrap_or_default());
    ///     }
    /// }
    /// # Ok(())
    /// # }
    /// ```
    pub fn prompt_stream_with_outcome(&self, text: impl Into<String>) -> EventStream {
        self.prompt_stream_with_content(text.into(), Vec::new(), |_| true, true)
    }

    /// Like [`Agent::prompt_stream`], with image attachments: the images
    /// become image content blocks appended to the starting user message
    /// (text first, then the images in order), exactly like
    /// [`Agent::prompt_with_images`]. The stream carries [`SdkEvent`]s only;
    /// pair it with [`Agent::usage_totals`] after settlement when totals are
    /// needed.
    ///
    /// # Examples
    ///
    /// ```no_run
    /// # async fn example() -> Result<(), pir_core::sdk::SdkError> {
    /// use futures_util::StreamExt;
    /// use pir_core::ai::types::ImageContent;
    /// use pir_core::sdk::{AgentBuilder, SdkEvent};
    ///
    /// # let agent = AgentBuilder::new().no_session().build().await?;
    /// let image = ImageContent {
    ///     data: "iVBORw0KGgo=".to_owned(),
    ///     mime_type: "image/png".to_owned(),
    /// };
    /// let mut events = agent.prompt_stream_with_images("Describe it.", vec![image]);
    /// while let Some(event) = events.next().await {
    ///     if let SdkEvent::MessageUpdate { delta, .. } = event {
    ///         print!("{delta}");
    ///     }
    /// }
    /// # Ok(())
    /// # }
    /// ```
    pub fn prompt_stream_with_images(
        &self,
        text: impl Into<String>,
        images: Vec<ImageContent>,
    ) -> EventStream {
        self.prompt_stream_with_content(text.into(), images, |_| true, false)
    }

    /// Shared streaming path: builds the bounded event channel and runs one
    /// prompt (text plus optional image blocks), reporting a rejected prompt
    /// on the stream itself. `capture_outcome` enables the settlement clone
    /// and the trailing [`SdkEvent::AgentOutcome`].
    fn prompt_stream_with_content<F>(
        &self,
        text: String,
        images: Vec<ImageContent>,
        filter: F,
        capture_outcome: bool,
    ) -> EventStream
    where
        F: Fn(&SdkEvent) -> bool + Send + Sync + 'static,
    {
        let filter: EventFilter = Arc::new(filter);
        // ONE bounded async channel: the synchronous event handler and the
        // async bridge plugin both `try_send` onto it, and the consumer reads
        // it directly. No blocking cross-stage handoff, so a slow consumer
        // can never deadlock a current_thread runtime.
        let capacity = self
            .inner
            .event_channel_capacity
            .load(Ordering::Relaxed)
            .max(1);
        let (event_tx, stream_rx) = tokio::sync::mpsc::channel::<SdkEvent>(capacity);

        // Admission FIRST, synchronously, before touching the sink: a second
        // stream must not attach (and must not later start a session prompt
        // whose bridge events would be routed to nobody after the winner
        // detached). The loser still gets the documented terminal pair.
        if self.inner.stream_active.swap(true, Ordering::SeqCst) {
            return rejected_event_stream(
                event_tx,
                stream_rx,
                "cannot start a prompt stream: another stream is already streaming for this agent",
            );
        }
        // A run started through ANOTHER entry point (`Agent::prompt`, a host
        // driving the session directly, or a manual compaction) already owns
        // the session. Reject before attaching, so its session-level events
        // are not mirrored onto this never-started stream.
        if self.inner.session.is_streaming() || self.inner.session.is_compacting() {
            self.inner.stream_active.store(false, Ordering::SeqCst);
            return rejected_event_stream(
                event_tx,
                stream_rx,
                "cannot start a prompt stream: the session is already busy with a run or compaction",
            );
        }

        // The sink is attached only after admission. A previously settled
        // stream may still hold its sender here until its task exits; this
        // run replaces it, and that older guard detaches only a channel that
        // still matches its own (`Sender::same_channel`).
        // The generation makes every later cleanup (this guard's Drop, or a
        // premature `release_admission`) scoped to THIS run: once another
        // stream is admitted, the older guard can neither clear the new
        // sink nor release its admission.
        // The counter stores the LAST allocated generation, so the admitted
        // run's id is the post-increment value. (Using `fetch_add`'s return
        // value here made the current counter already one ahead, so
        // `owns_generation()` was false from the start and the admission was
        // never released.)
        let generation = self.inner.stream_generation.fetch_add(1, Ordering::SeqCst) + 1;
        let sender = event_tx.clone();
        {
            let mut sink = self
                .inner
                .sink
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            sink.loop_tool_updates.clear();
            sink.sender = Some(sender.clone());
        }
        // The stream exists now, so session-level events have somewhere to
        // go: install the bridge (once per session) before the run starts.
        // `Agent::prompt` never reaches this point and therefore never holds
        // a permanent session-event subscription.
        self.ensure_session_event_bridge();

        // Detached (`background: true`) tool calls must outlive the prompt
        // that started them. `prompt` already runs on the process-wide worker
        // runtime, but `prompt_stream` uses a throw-away runtime per run, so
        // bind the session to the long-lived worker before the run starts.
        // `Handle::current()` (the fallback) would tie a detached call to the
        // streaming run and drop it with the run's runtime.
        self.inner
            .session
            .set_background_runtime(agent_worker_runtime().handle().clone());

        let session = Arc::clone(&self.inner.session);
        // RAII: created before the task is spawned and moved into it, so the
        // sink detaches and the admission flag clears on normal completion,
        // cancellation, and panic alike.
        let run_guard = StreamRunGuard {
            inner: Arc::clone(&self.inner),
            generation,
            sender,
            admission_released: AtomicBool::new(false),
        };
        // Read the shutdown flag INSIDE the task, not here: the task does not
        // poll until the caller yields, so `prompt_stream(..)` followed by
        // `shutdown().await` (a documented teardown order) must still observe
        // the shutdown and reject on the stream instead of starting a run on a
        // torn-down plugin surface.
        let agent = Arc::clone(&self.inner);
        let outcome_slot: Arc<Mutex<Option<AgentOutcome>>> = Arc::new(Mutex::new(None));
        // The loop's `AgentEnd` is per low-level run, not per prompt run: a
        // session may issue further requests (`agent_before_settle`
        // continuation, overflow recovery) after it. This flag carries the
        // FINAL loop run's aborted state to the terminal event the task below
        // emits once the whole session run has settled.
        let settled_aborted = Arc::new(AtomicBool::new(false));
        // A clone kept out of the handler so the task can report a rejected
        // prompt (the session refuses a second concurrent run) on the stream.
        let reject_tx = event_tx.clone();
        // Flipped once the terminal event was delivered; a detached background
        // tool may still hold the handler, and it must not push anything after
        // `AgentSettled`.
        let stream_closed = Arc::new(AtomicBool::new(false));
        let handler = self.event_handler(
            Arc::clone(&outcome_slot),
            Arc::clone(&settled_aborted),
            // Weak: the loop clones this handler into every tool context, and
            // a detached (`background: true`) call outlives the prompt. A
            // strong clone would keep the event channel open after
            // `AgentSettled` and hang a consumer collecting the stream; the
            // run's own senders below keep it open for the run itself.
            Some(event_tx.downgrade()),
            Arc::clone(&stream_closed),
            filter,
            capture_outcome,
        );
        // Image blocks are appended to the starting user message by the
        // session path; a text-only prompt keeps the unchanged `prompt()` API.
        let images = images
            .into_iter()
            .map(ContentBlock::Image)
            .collect::<Vec<_>>();
        // NOT `tokio::spawn`: the agent run needs a 16 MiB stack, not the
        // runtime worker's platform default (see SDK_AGENT_TASK_STACK_BYTES).
        //
        // The task runs on a THROW-AWAY runtime: it dies when this prompt
        // settles. A `background: true` tool must outlive the prompt, so the
        // session spawns detached calls on the process-wide runtime instead
        // (see `AgentSession::set_background_runtime`; `prompt_stream_with_content`
        // binds it before the run). Without that, a background call still
        // running at settle was dropped with this runtime — no completion, no
        // `BackgroundToolEnd`, nothing persisted.
        let failure_tx = reject_tx.clone();
        spawn_agent_task(
            async move {
                // Owns the sink detach and the fallback admission release.
                let _run_guard = run_guard;
                // Owns the sink detach and the fallback admission release. The
                // admission is released explicitly as soon as the session run
                // settles (below), BEFORE the backpressured terminal sends: a
                // consumer that keeps this stream but stops polling must not hold
                // the agent's streaming slot. The sink is detached at that same
                // settle boundary, before the terminal sends, so a late bridge
                // update can never be queued after `AgentSettled`.
                //
                // `terminal` is the terminal pair's witness: it is cleared by
                // whichever path sends `PromptRejected` or `AgentSettled`, and a
                // panic on this task's thread unwinds into the guard's `Drop`,
                // which still sends the pair. The documented "the stream always
                // ends with AgentSettled for a live receiver" guarantee therefore
                // holds for a panicking run too.
                let terminal = Arc::new(TerminalWitness {
                    sender: reject_tx.clone(),
                    sent: AtomicBool::new(false),
                });
                let _terminal_guard = TerminalPairGuard {
                    terminal: Arc::clone(&terminal),
                };
                if agent.shut_down.load(Ordering::SeqCst) {
                    // The run never started, so the admission is free BEFORE the
                    // backpressured terminal sends — exactly like the settled
                    // path below. The guard's generation check keeps a newer
                    // stream's admission untouched.
                    _run_guard.release_admission();
                    // Nothing else of this run may reach the stream: close the
                    // observer and detach the sink before the terminal pair.
                    stream_closed.store(true, Ordering::SeqCst);
                    _run_guard.detach_sink();
                    // Rejection terminals are sent with backpressure (this task is
                    // async, so waiting cannot stall the agent loop) — a caller
                    // that configured a tiny channel must still observe the
                    // documented `PromptRejected` + `AgentSettled` pair.
                    send_terminal_pair(
                        &terminal,
                        &reject_tx,
                        SdkEvent::PromptRejected {
                            message: "agent has been shut down".to_owned(),
                        },
                        false,
                    )
                    .await;
                } else {
                    // A prompt that never starts (already streaming, shut down,
                    // session storage failure) must still terminate the stream
                    // with a terminal settled event, never silently end it.
                    let result = if images.is_empty() {
                        session.prompt(text.as_str(), handler).await
                    } else {
                        session
                            .prompt_with_images(text.as_str(), images, handler)
                            .await
                    };
                    // `session.prompt` returns only after the whole prompt run
                    // settled (every `agent_before_settle` continuation and
                    // post-run recovery included), so this is the SDK's terminal
                    // point. The run owns the session no more: free the streaming
                    // admission before the terminal sends, whose backpressure can
                    // wait indefinitely on a consumer that stopped polling. Deliver
                    // the outcome and the settled event with backpressure: terminal
                    // events are not best-effort like the intermediate stream. The
                    // guard then detaches the sink before the task exits.
                    _run_guard.release_admission();
                    // Detach BEFORE the terminal sends: a detached background
                    // tool may still hold the loop's event handler (it forwards
                    // through the weak channel) and the plugin fan-out (which
                    // pushes through this sink). Nothing it produces may land
                    // after `AgentSettled`, so the stream's last event is always
                    // its terminal.
                    _run_guard.detach_sink();
                    match result {
                        Ok(terminal_message) => {
                            if capture_outcome {
                                let outcome = outcome_slot
                                    .lock()
                                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                                    .take();
                                let outcome = match outcome {
                                    Some(outcome) => outcome,
                                    // Defensive: a run that returned a terminal
                                    // message without an `AgentEnd` capture.
                                    None => AgentOutcome::from_terminal(terminal_message),
                                };
                                let _ = reject_tx
                                    .send(SdkEvent::AgentOutcome(Box::new(outcome)))
                                    .await;
                            }
                            let aborted = settled_aborted.load(Ordering::SeqCst);
                            mark_terminal_sent(&terminal);
                            // Close the run's observer BEFORE the terminal event
                            // enters the channel: a detached background tool may
                            // still call the handler afterwards, and nothing may
                            // follow `AgentSettled` on the stream.
                            stream_closed.store(true, Ordering::SeqCst);
                            let _ = reject_tx.send(SdkEvent::AgentSettled { aborted }).await;
                        }
                        Err(error) => {
                            send_terminal_pair(
                                &terminal,
                                &reject_tx,
                                SdkEvent::PromptRejected {
                                    message: error.to_string(),
                                },
                                settled_aborted.load(Ordering::SeqCst),
                            )
                            .await;
                        }
                    }
                }
            },
            // The future never got to run (thread/runtime spawn failure):
            // deliver the terminal pair from a plain thread, so the stream
            // still ends with `PromptRejected` + `AgentSettled` exactly as
            // documented.
            move || {
                deliver_rejection_pair_off_thread(failure_tx, "the SDK agent task could not start");
            },
        );

        // A concrete `Unpin` stream: `.recv()` needs no pinning, and
        // `StreamExt::next()` still works through the `Stream` impl.
        sdk_event_stream(stream_rx)
    }

    /// Install the session-event → prompt-stream bridge on first stream use.
    ///
    /// The subscription has no unsubscribe handle, so installing it at build
    /// time made it permanent even for agents that only ever call
    /// [`Agent::prompt`]. The session's `entry_appended` payload gate counts
    /// any subscriber other than its own bridge as a reason to materialize the
    /// wire entry; a stream-less agent would pay that clone on every append
    /// for an event nobody can receive. Deferring installation keeps the gate
    /// closed until a stream actually exists, and a stream run installs it
    /// before its first prompt reaches the session.
    fn ensure_session_event_bridge(&self) {
        if self
            .inner
            .session_bridge_installed
            .swap(true, Ordering::SeqCst)
        {
            return;
        }
        let event_sink = Arc::clone(&self.inner.sink);
        self.inner.session.on_session_event(Arc::new(move |event| {
            // Project lazily: between runs the sink may already be detached
            // again, and the projection would clone the entry JSON for
            // nobody. This handler owns its event (the fan-out hands the last
            // subscriber the original), so the owned projection moves the
            // payload into the SDK event instead of deep-cloning it.
            super::event::push_to_sink_lazy(&event_sink, || {
                SdkEvent::from_session_event_owned(event)
            });
        }));
    }

    /// Build the per-run event handler: maps loop events into SDK events,
    /// captures the run outcome (`capture_outcome`; `false` on the plain
    /// streaming path so settlement clones nothing), records the final loop
    /// run's aborted state, applies the event filter, and (optionally) pushes
    /// events to the streaming sink.
    ///
    /// Terminal events are NOT produced here: [`SdkEvent::AgentSettled`] (and
    /// [`SdkEvent::AgentOutcome`] when captured) is emitted by the caller
    /// after [`crate::agent_session::AgentSession::prompt`] returns, because
    /// the session can re-enter the agent loop (`agent_before_settle`
    /// continuation) before the prompt run settles.
    ///
    /// `MessageEnd` is de-duplicated: the internal loop emits a terminal
    /// stream event on both the consumed-stream and the final-message paths,
    /// so a run can observe two `StreamEnd`s per turn; the SDK surfaces one
    /// `MessageEnd` per `MessageStart`. The de-duplication tracks only the
    /// ASSISTANT pair; the non-assistant
    /// [`SdkEvent::TranscriptMessageStart`]/[`SdkEvent::TranscriptMessageEnd`]
    /// pair (and every other event) passes through one-for-one. The filter
    /// runs after the dedup, on the final SDK event, and also gates pushes to
    /// this run's own `event_tx`.
    ///
    /// Pushes are always non-blocking (`try_send`): a full channel drops the
    /// event instead of stalling the loop. A non-streaming run (`event_tx`
    /// `None`, [`Agent::prompt`]) forwards nothing at all — it must never
    /// feed a stream owned by a different run.
    fn event_handler(
        &self,
        outcome_slot: Arc<Mutex<Option<AgentOutcome>>>,
        settled_aborted: Arc<AtomicBool>,
        event_tx: Option<tokio::sync::mpsc::WeakSender<SdkEvent>>,
        stream_closed: Arc<AtomicBool>,
        filter: EventFilter,
        capture_outcome: bool,
    ) -> EventHandler {
        let awaiting_message_end = Arc::new(std::sync::atomic::AtomicBool::new(false));
        // A non-streaming run has no sink: only the terminal `AgentEnd`
        // carries data it reads (the outcome capture). Everything else would
        // be projected into an `SdkEvent` and dropped immediately, so take a
        // fast path that skips the projection entirely.
        let has_stream = event_tx.is_some();
        // The loop projection is the authoritative producer for tool updates
        // it observes (top-level and nested calls). Record each delivered
        // update on the shared sink so the plugin-host bridge, which receives
        // the same update through the plugin fan-out, does not enqueue a
        // second copy of the same `ToolExecutionUpdate` (PIR-SDK-006).
        let tool_update_sink = Arc::clone(&self.inner.sink);
        Arc::new(move |event: AgentEvent| {
            // Once the run's terminal event has been sent, this handler may
            // still be held by a detached background tool. Forward nothing:
            // the stream's documented last event is `AgentSettled`. A
            // non-streaming run never sets the flag (it has no stream), and
            // `AgentEnd` below still reaches the outcome capture.
            if has_stream && stream_closed.load(Ordering::SeqCst) {
                return;
            }
            // Record the run's terminal aborted flag from the ONE event that
            // carries it. The SDK's terminal event is emitted after the whole
            // session run settles, not here.
            if let AgentEvent::AgentEnd { result } = &event {
                settled_aborted.store(result.aborted, Ordering::SeqCst);
            }
            if !has_stream {
                if let AgentEvent::AgentEnd { result } = &event {
                    if capture_outcome {
                        *outcome_slot
                            .lock()
                            .unwrap_or_else(std::sync::PoisonError::into_inner) =
                            Some(super::event::loop_outcome(result));
                    }
                }
                return;
            }
            let (sdk_event, outcome) = super::event::from_loop_event(event, capture_outcome, true);
            if let Some(outcome) = outcome {
                *outcome_slot
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(outcome);
            }
            let awaiting_end = &awaiting_message_end;
            let sdk_event = match sdk_event {
                Some(SdkEvent::MessageStart) => {
                    awaiting_end.store(true, std::sync::atomic::Ordering::SeqCst);
                    Some(SdkEvent::MessageStart)
                }
                Some(event @ SdkEvent::MessageEnd { .. }) => {
                    if awaiting_end.swap(false, std::sync::atomic::Ordering::SeqCst) {
                        Some(event)
                    } else {
                        None
                    }
                }
                other => other,
            };
            // Caller-supplied filter: drop the event entirely when the
            // predicate rejects it (the outcome capture above already ran).
            // A filtered-out update must not sneak back into the stream
            // through the bridge, so it is recorded as delivered (there is
            // deliberately no copy to make up for it).
            let keep = sdk_event.as_ref().is_none_or(|event| filter(event));
            if !keep {
                if let Some(update @ SdkEvent::ToolExecutionUpdate { .. }) = sdk_event.as_ref() {
                    super::event::record_loop_tool_update(&tool_update_sink, update);
                }
            } else if let Some(event) = sdk_event {
                if matches!(event, SdkEvent::ToolExecutionUpdate { .. }) {
                    // Send + record atomically: a full channel must leave the
                    // fingerprint unrecorded so the bridge copy can deliver
                    // this update (PIR-SDK-018 R48 exactly-once).
                    super::event::deliver_loop_tool_update(&tool_update_sink, event);
                } else {
                    forward_stream_event(&event_tx, event);
                }
            }
        })
    }

    /// Set the capacity (in events) of the bounded channel used by
    /// subsequent streaming runs on this agent. Defaults to 1024, which is
    /// far above any realistic event burst. Values below 1 are clamped to 1.
    ///
    /// The capacity is read when a stream starts, so the change applies to
    /// the next [`Agent::prompt_stream`] (or
    /// [`Agent::prompt_stream_with_outcome`]) call. As documented there, a
    /// full channel drops events rather than blocking the run.
    pub fn set_event_channel_capacity(&self, capacity: usize) {
        self.inner
            .event_channel_capacity
            .store(capacity.max(1), Ordering::Relaxed);
    }

    /// The capacity used by the next streaming run (see
    /// [`Agent::set_event_channel_capacity`]).
    pub fn event_channel_capacity(&self) -> usize {
        self.inner.event_channel_capacity.load(Ordering::Relaxed)
    }

    /// Queue a steering message. It is queued immediately and delivered when
    /// a prompt run consumes it: during the in-flight run (after the current
    /// assistant turn finishes its tool calls, before the next model request)
    /// or, between runs, at the start of the next prompt run.
    pub fn steer(&self, text: impl Into<String>) {
        self.inner.session.steer(text.into().as_str());
    }

    /// Queue a follow-up message. It is queued immediately and delivered once
    /// a prompt run has otherwise finished its turns: the run in flight (or
    /// the next prompt run, when the agent is idle) picks it up and continues.
    pub fn follow_up(&self, text: impl Into<String>) {
        self.inner.session.follow_up(text.into().as_str());
    }

    /// Install (or clear) the per-tool lifecycle hooks every subsequent run
    /// uses (upstream `AgentLoopConfig.beforeToolCall` / `afterToolCall`).
    ///
    /// `before` runs after argument validation and before execution (it may
    /// block the call and set the batch termination hint); `after` runs after
    /// the tool and before `tool_execution_end` (it may replace the result's
    /// content/details/error flag/usage and set termination). The extension
    /// `tool_call` / `tool_result` faces keep their upstream timing and run
    /// exactly once. Passing `None` clears the hooks; a change applies to runs
    /// started after it.
    pub fn set_tool_hooks(&self, hooks: Option<Arc<crate::agent::tool_execution::ToolHooks>>) {
        self.inner.session.set_tool_hooks(hooks);
    }

    /// The installed per-tool lifecycle hooks, if any.
    pub fn tool_hooks(&self) -> Option<Arc<crate::agent::tool_execution::ToolHooks>> {
        self.inner.session.tool_hooks()
    }

    /// Abort the in-flight run. The run settles with
    /// [`SdkEvent::AgentSettled { aborted: true }`] / an aborted
    /// [`AgentOutcome`]. No-op between runs.
    pub fn abort(&self) {
        self.inner.session.abort();
    }

    /// Compact the conversation now. Returns the compaction summary details
    /// (tokens before, entries kept). Fails when nothing can be compacted
    /// or the summarizer call fails.
    pub async fn compact(&self) -> Result<crate::compaction::CompactionResult, SdkError> {
        self.inner
            .session
            .compact(None)
            .await
            .map_err(SdkError::from_anyhow)
    }

    /// Whether a prompt run is currently in flight.
    pub fn is_streaming(&self) -> bool {
        self.inner.session.is_streaming()
    }

    /// Whether a compaction run (manual, threshold or overflow) is in flight.
    pub fn is_compacting(&self) -> bool {
        self.inner.session.is_compacting()
    }

    /// Whether the agent is idle: no prompt run AND no compaction is in
    /// flight. A manual compaction is not a run (`is_streaming()` stays
    /// false) but still owns the transcript, so `is_idle` must include it or
    /// embedders would submit a prompt the session has to reject.
    pub fn is_idle(&self) -> bool {
        !self.is_streaming() && !self.is_compacting()
    }

    /// Steering plus follow-up messages queued but not yet delivered
    /// (upstream `session.pendingMessageCount`). Settles back to zero once the
    /// run consumes them; a steering message queued while idle is delivered
    /// by the next prompt run.
    pub fn pending_message_count(&self) -> usize {
        self.inner.session.pending_message_count()
    }

    /// The tools the next run declares to the model: the session's active
    /// loadout after the builder's tool selection
    /// ([`crate::sdk::AgentBuilder::tools`] /
    /// [`crate::sdk::AgentBuilder::exclude_tools`] /
    /// [`crate::sdk::AgentBuilder::no_tools`]) has been applied to the
    /// MERGED registry (builder-registered tools plus every tool registered
    /// by the attached plugin host). Hidden tools are excluded;
    /// `codemode`/`deferred` tools that are not active are callable but not
    /// declared, so they are not listed here until something activates them.
    /// Sorted by name so the snapshot is deterministic.
    ///
    /// This is the live declaration view: plugin tools registered after the
    /// build appear once active, and a tool removed by a plugin disappears.
    /// Which subset a single run actually declares can still be narrowed by
    /// loadout hooks (`prepareLoadout`), which run per prompt.
    ///
    /// # Examples
    ///
    /// ```no_run
    /// # async fn example() -> Result<(), pir_core::sdk::SdkError> {
    /// # let agent = pir_core::sdk::AgentBuilder::new().no_session().build().await?;
    /// for tool in agent.tools() {
    ///     println!("{}: {}", tool.name, tool.description);
    /// }
    /// # Ok(())
    /// # }
    /// ```
    pub fn tools(&self) -> Vec<ToolInfo> {
        let (registry, active) = self
            .inner
            .session
            .active_tool_snapshot(self.inner.session.plugin_host());
        let mut tools: Vec<ToolInfo> = Vec::with_capacity(active.len());
        for name in active.iter() {
            let Some(tool) = registry.get(name) else {
                continue;
            };
            tools.push(ToolInfo {
                name: tool.name().to_owned(),
                description: tool.description().to_owned(),
                parameters: tool.parameters(),
            });
        }
        tools.sort_by(|left, right| left.name.cmp(&right.name));
        tools
    }

    /// Drain the presentation-class extension notifications queued by the
    /// session's plugin host (upstream `ctx.ui.notify`/`setStatus`/`setTitle`
    /// and the other records the TUI drain consumes), for headless hosts that
    /// render them themselves.
    ///
    /// Actionable notifications (`setModel`, `setThinkingLevel`,
    /// `setActiveTools`, `abort`, ...) are left in the queue for the session
    /// host to apply at the end of the run — the two classes partition the
    /// queue exactly like the TUI/session drains. The underlying sink is
    /// drain-only (there is no non-draining peek), so a `notifications()`
    /// snapshot is intentionally not exposed; call this when you are ready to
    /// consume the queue. Returns an empty vector when the session has no JS
    /// extension runtime.
    pub fn take_notifications(&self) -> Vec<crate::extensions::Notification> {
        self.inner
            .session
            .plugin_host()
            .map(|host| host.take_notifications(crate::extensions::Notification::is_presentation))
            .unwrap_or_default()
    }

    /// Subscribe to the session-level events that are not tied to one prompt
    /// stream: queue changes, compaction lifecycle, transcript appends,
    /// session-name changes, thinking-level changes, out-of-loop bash output,
    /// transport/summarizer retries, background tool completions, and
    /// `AgentSettled`.
    ///
    /// This is the [`Agent`]-facade counterpart of
    /// [`AgentSession::on_session_event`](crate::agent_session::AgentSession::on_session_event)
    /// and the subscription to use when the agent is driven with
    /// [`Agent::prompt`] (which has no [`SdkEvent`] stream) or when a host
    /// wants session events between prompt runs. Handlers run synchronously on
    /// the emitting task: keep them cheap and hand off to a channel/thread for
    /// anything heavier. A subscription lives for the session's lifetime
    /// (there is no unsubscribe handle), so register one handler and fan out
    /// inside it if needed.
    ///
    /// Project an event onto the typed SDK surface with
    /// [`SdkEvent::from_session_event`](crate::sdk::SdkEvent::from_session_event);
    /// that projection returns `None` for `SessionEvent::AgentSettled`, whose
    /// SDK stream terminal is emitted by the run driver.
    ///
    /// # Examples
    ///
    /// ```no_run
    /// # async fn example() -> Result<(), pir_core::sdk::SdkError> {
    /// # let agent = pir_core::sdk::AgentBuilder::new().no_session().build().await?;
    /// use pir_core::sdk::{SessionEvent, SdkEvent};
    ///
    /// agent.on_session_event(|event| {
    ///     let projected = SdkEvent::from_session_event(&event);
    ///     if matches!(&event, SessionEvent::EntryAppended { .. }) {
    ///         // Mirror the transcript append in a host UI / audit log.
    ///     }
    ///     let _ = projected;
    /// });
    /// # Ok(())
    /// # }
    /// ```
    pub fn on_session_event<F>(&self, handler: F)
    where
        F: Fn(SessionEvent) + Send + Sync + 'static,
    {
        self.inner.session.on_session_event(Arc::new(handler));
    }

    /// The agent config directory this agent identifies with (D2).
    ///
    /// [`crate::sdk::AgentBuilder::agent_dir`] when the caller supplied one,
    /// else the process environment (`PIR_AGENT_DIR` /
    /// `PIR_CODING_AGENT_DIR` / `PI_CODING_AGENT_DIR`, else `~/.pi/agent`)
    /// resolved once at build. Every session-scoped settings, `auth.json` and
    /// sessions-root read of this agent goes through this value, so a
    /// mid-process environment change never re-points a live agent (D9).
    pub fn agent_dir(&self) -> &Path {
        &self.inner.agent_dir
    }

    /// The directory fresh session files are created in, when session storage
    /// is enabled (D9).
    ///
    /// Build-bound: resolved once, from the agent's own directory for
    /// [`SessionMode::DefaultDir`](crate::sdk::SessionMode::DefaultDir) or
    /// from the explicit directory/file the caller passed. Unlike every other
    /// agent-dir reader, it does NOT follow the process environment after the
    /// build — a session belongs to the directory (and cwd) it was created
    /// under, and [`Agent::new_session`] / [`Agent::continue_session`] keep
    /// writing there. Build a new agent (with a new
    /// [`crate::sdk::AgentBuilder::agent_dir`]) to change roots.
    pub fn session_dir(&self) -> Option<&Path> {
        self.inner.session_dir.as_deref()
    }

    /// The live session facade behind this agent.
    ///
    /// Test/host seam for wrapping a plugin-attached agent in
    /// [`crate::sdk::AgentSessionRuntime`] (the runtime's fork/switch lifecycle
    /// needs the same session the agent drives). Not part of the stable
    /// surface.
    #[doc(hidden)]
    pub fn session_arc(&self) -> Arc<AgentSession> {
        Arc::clone(&self.inner.session)
    }

    /// Full current model metadata for UI/catalog hosts.
    pub fn model_info(&self) -> pir_ai_types::Model {
        self.inner.session.current_model()
    }

    /// Models the current session registry can serve.
    pub fn available_models(&self) -> Vec<pir_ai_types::Model> {
        self.inner.session.available_models()
    }

    /// Thinking ladder supported by the current model.
    pub fn available_thinking_levels(&self) -> Vec<pir_ai_types::ThinkingLevel> {
        self.inner.session.available_thinking_levels()
    }

    /// The working directory captured when the agent was built.
    pub fn cwd(&self) -> &Path {
        &self.inner.cwd
    }

    ///
    /// The file itself is created lazily by the first persisted message, so
    /// a freshly built agent may report a path that does not exist yet.
    pub fn session_path(&self) -> Option<PathBuf> {
        self.inner
            .session
            .session_path()
            .filter(|path| !path.as_os_str().is_empty())
    }

    /// The persisted session id, when session storage is enabled. Refreshed
    /// by [`Agent::new_session`] and [`Agent::attach_session`].
    pub fn session_id(&self) -> Option<String> {
        self.inner.session.session_id()
    }

    /// The current session display name, if any (upstream
    /// `session.sessionName`). A cleared name (empty or `None`) reads as
    /// `None`.
    pub async fn session_name(&self) -> Option<String> {
        self.inner
            .session
            .session_name()
            .await
            .filter(|name| !name.trim().is_empty())
    }

    /// Set or clear the session display name (upstream `/name` →
    /// `sessionManager.appendSessionInfo`). Persisted as a `session_info`
    /// entry when the session has storage; kept in memory otherwise. Passing
    /// `None` clears it. Returns the normalized name the session reports back
    /// (upstream warns when it differs from the input); `None` when cleared.
    ///
    /// Every set and clear goes through the session's one name mutator, so
    /// `SessionInfoChanged` is emitted for both (a clear carries
    /// `name: None` and appends the empty `session_info` entry on a persisted
    /// session, exactly like the TUI/RPC/extension paths).
    ///
    /// # Examples
    ///
    /// ```no_run
    /// # async fn example() -> Result<(), pir_core::sdk::SdkError> {
    /// # let agent = pir_core::sdk::AgentBuilder::new().no_session().build().await?;
    /// agent.set_session_name(Some("Refactor plan")).await?;
    /// assert_eq!(agent.session_name().await.as_deref(), Some("Refactor plan"));
    /// agent.set_session_name(None).await?;
    /// assert_eq!(agent.session_name().await, None);
    /// # Ok(())
    /// # }
    /// ```
    pub async fn set_session_name(&self, name: Option<&str>) -> Result<Option<String>, SdkError> {
        let normalized = self
            .inner
            .session
            .set_session_name_opt(name)
            .await
            .map_err(SdkError::from_anyhow)?;
        Ok(normalized.filter(|name| !name.trim().is_empty()))
    }

    /// Reject a session switch while a run OR a compaction owns the session.
    ///
    /// `is_streaming()` alone is not enough: a MANUAL compaction
    /// ([`Agent::compact`]) claims the session without setting the streaming
    /// flag, and swapping the storage under it would let the compaction append
    /// its summary entry to the replacement transcript (the compactor reads the
    /// session manager after the summarizer call). The same
    /// `is_streaming() || is_compacting()` gate the session host's
    /// `/reload` path uses.
    fn ensure_session_switch_allowed(&self, action: &str) -> Result<(), SdkError> {
        if self.is_streaming() {
            return Err(SdkError::Other(format!(
                "cannot {action} while a run is in flight"
            )));
        }
        if self.inner.session.is_compacting() {
            return Err(SdkError::Other(format!(
                "cannot {action} while a compaction is in flight"
            )));
        }
        Ok(())
    }

    /// Start a fresh session in the agent's session directory (upstream
    /// `newSession`): a new session file id/path, an empty transcript, and
    /// the same runtime, tools, and plugins. The previous session file is
    /// left untouched; [`Agent::usage_totals`] restarts from zero.
    ///
    /// Fails when the agent has no session storage
    /// ([`SessionMode::None`](crate::sdk::SessionMode::None)), when a run or a
    /// manual compaction is in flight (the transcript must not switch under a
    /// live run, and a compaction appends to the transcript it started
    /// against), or when a `session_before_switch` plugin handler cancels the
    /// switch.
    pub async fn new_session(&self) -> Result<(), SdkError> {
        self.ensure_session_switch_allowed("start a new session")?;
        let Some(session_dir) = self.inner.session_dir.clone() else {
            return Err(SdkError::Session(
                "session storage is disabled; new_session requires a persistent agent".to_owned(),
            ));
        };
        let cwd_text = self.inner.cwd.to_string_lossy();
        let manager = SessionManager::create(&cwd_text, &session_dir)
            .map_err(|error| SdkError::Session(error.to_string()))?;
        // A background call of the OLD session must never write into the new
        // transcript (same guard the TUI's `/new` applies).
        self.inner.session.abort_all_background();
        if self.inner.session.replace_session_storage(manager).await {
            self.set_usage_totals(UsageSnapshot::default());
            Ok(())
        } else {
            Err(SdkError::Session(
                "the session switch was cancelled by a plugin".to_owned(),
            ))
        }
    }

    /// Attach an existing session file, replaying its transcript for the next
    /// prompt (the SDK equivalent of the TUI's `/resume` `OpenSession`: open
    /// the file, swap the live session storage, and continue from the loaded
    /// branch). The file is opened tail-first like the TUI/print hosts; a run
    /// widens a paged session before building its context, so no transcript
    /// is silently truncated.
    ///
    /// The switch also restores the session's recorded model and thinking
    /// level and recomputes [`Agent::usage_totals`] from the loaded history.
    /// The recorded settings are skipped for a model/thinking level the
    /// builder pinned explicitly (`.endpoint(...)`, `.model(...)`,
    /// `.with_registry(...)`, `.thinking_level(...)`) or one changed later
    /// through [`Agent::set_model`] / [`Agent::set_thinking_level`].
    ///
    /// Fails when a run or a manual compaction is in flight, when the agent
    /// has no session storage
    /// ([`SessionMode::None`](crate::sdk::SessionMode::None)), when the file
    /// cannot be opened, or when a `session_before_switch` plugin handler
    /// cancels the switch.
    pub async fn attach_session(&self, path: &Path) -> Result<(), SdkError> {
        self.ensure_session_switch_allowed("attach a session")?;
        if self.inner.session.session_manager().is_none() {
            return Err(SdkError::Session(
                "session storage is disabled; attach_session requires a persistent agent"
                    .to_owned(),
            ));
        }
        let manager = crate::coding_agent::session_resolve::open_session_tail_first(path)
            .map_err(|error| SdkError::Session(error.to_string()))?;
        self.attach_manager(manager).await
    }

    /// Resume the most recent session for the agent's working directory
    /// (upstream `--continue` / `SessionManager::continue_recent`), or start a
    /// fresh one when the directory has no session yet. Like
    /// [`Agent::attach_session`], the switch restores the session's recorded
    /// model/thinking level (unless pinned) and recomputes the usage totals.
    ///
    /// Requires session storage; fails while a run or a manual compaction is in
    /// flight or when a `session_before_switch` plugin handler cancels the
    /// switch.
    pub async fn continue_session(&self) -> Result<(), SdkError> {
        self.ensure_session_switch_allowed("continue a session")?;
        if self.inner.session.session_manager().is_none() {
            return Err(SdkError::Session(
                "session storage is disabled; continue_session requires a persistent agent"
                    .to_owned(),
            ));
        }
        let Some(session_dir) = self.inner.session_dir.clone() else {
            return Err(SdkError::Session(
                "session storage is disabled; continue_session requires a persistent agent"
                    .to_owned(),
            ));
        };
        let cwd_text = self.inner.cwd.to_string_lossy();
        let manager = SessionManager::continue_recent(&session_dir, &cwd_text)
            .map_err(|error| SdkError::Session(error.to_string()))?;
        self.attach_manager(manager).await
    }

    /// Replace the live session with an empty in-memory transcript: the
    /// current branch is dropped and nothing is written to disk. The agent
    /// keeps its runtime, tools, and plugins; [`Agent::usage_totals`]
    /// restarts from zero.
    ///
    /// Requires session storage: an agent built with
    /// [`SessionMode::None`](crate::sdk::SessionMode::None) has no stored
    /// branch to replace and this call fails with [`SdkError::Session`] (its
    /// ephemeral transcript is the session itself — build a fresh agent to
    /// discard it). The call also fails while a run or a manual compaction is
    /// in flight, or when a `session_before_switch` plugin handler cancels the
    /// switch.
    pub async fn reset(&self) -> Result<(), SdkError> {
        self.ensure_session_switch_allowed("reset a session")?;
        if self.inner.session.session_manager().is_none() {
            return Err(SdkError::Session(
                "session storage is disabled; reset requires a persistent agent".to_owned(),
            ));
        }
        let cwd_text = self.inner.cwd.to_string_lossy();
        let manager = SessionManager::in_memory(&cwd_text, None)
            .map_err(|error| SdkError::Session(error.to_string()))?;
        // A background call of the OLD session must never write into the
        // fresh transcript.
        self.inner.session.abort_all_background();
        if self.inner.session.replace_session_storage(manager).await {
            self.set_usage_totals(UsageSnapshot::default());
            Ok(())
        } else {
            Err(SdkError::Session(
                "the session switch was cancelled by a plugin".to_owned(),
            ))
        }
    }

    /// Shared attach body: recompute the loaded session's totals and restore
    /// its recorded model/thinking level, then swap the live storage.
    async fn attach_manager(&self, manager: SessionManager) -> Result<(), SdkError> {
        // The branch may record a VIRTUAL model (`record_virtual_selection`),
        // whose catalog entry only exists once its persisted
        // `pi.virtual-model-state` registration is in the registry overlay.
        // Restore that FIRST: looking the recorded selection up against an
        // overlay without it silently kept the current model.
        let declared_virtual = crate::agent_session::restore_virtual_models_from(
            self.inner.session.provider_registry().as_ref(),
            &manager,
        );
        // Read the recorded settings and totals BEFORE the swap: a paged
        // session streams its skipped prefix one entry at a time, so this
        // never materializes the whole transcript.
        //
        // Only the two SETTINGS fields are needed here, and they live in
        // state entries on the leaf path. Building the full projection (the
        // old shape) cloned every message of the conversation just to read
        // `projection.model`, which made attaching a medium/large session pay
        // an avoidable transcript-sized copy.
        let recorded = session_recorded_settings(&manager);
        let recorded_model = recorded.model;
        // `get_session_context_settings` defaults the level to "off" when the
        // branch never recorded one; only an explicit change entry may
        // override the agent's current level.
        let recorded_thinking = recorded.thinking;
        let totals = session_history_totals(&manager);
        let session_id = manager.id().to_owned();
        // Validate + resolve BEFORE the swap: a resumed branch whose recorded
        // virtual model cannot be rebuilt must fail with nothing changed.
        let mut restored_model = None;
        if !self.inner.model_pinned.load(Ordering::SeqCst) {
            if let Some((provider, model_id)) = recorded_model {
                let key_matches_provider = self
                    .inner
                    .api_key_provider
                    .as_deref()
                    .is_none_or(|key_provider| key_provider == provider);
                if key_matches_provider {
                    match self.inner.session.find_model(&provider, &model_id) {
                        Some(model) => restored_model = Some(model),
                        // A recorded VIRTUAL model this process cannot rebuild is
                        // an error, never a silent stay-on-the-previous-model.
                        None => {
                            if declared_virtual
                                .iter()
                                .any(|(p, id)| p == &provider && id == &model_id)
                            {
                                return Err(SdkError::NoModel {
                                    message: format!(
                                        "session {session_id} records the virtual model \
                                         `{provider}/{model_id}`, which cannot be restored: no \
                                         `{entry}` registration for it on the branch (re-install \
                                         the extension that registered it)",
                                        entry = crate::ai::virtual_::VIRTUAL_MODEL_STATE_ENTRY,
                                    ),
                                });
                            }
                        }
                    }
                }
            }
        }
        // A background call of the old session must never write into the
        // attached transcript.
        self.inner.session.abort_all_background();
        if !self.inner.session.replace_session_storage(manager).await {
            return Err(SdkError::Session(
                "the session switch was cancelled by a plugin".to_owned(),
            ));
        }
        self.set_usage_totals(totals);
        if let Some(model) = restored_model {
            // `"restore"`, not `"set"`: a resume's recorded selection is the
            // upstream `_emitModelSelect(..., "restore")` case a plugin/host
            // keys on, exactly like the TUI's `/resume` path. `set_model`
            // would report a resume as a user-initiated switch.
            self.inner
                .session
                .restore_model(model)
                .await
                .map_err(SdkError::from_anyhow)?;
        }
        // Apply the model first: the thinking level is clamped against it.
        //
        // The clamp runs even when the branch records no explicit level (and
        // when the level is pinned): the CURRENT level may be one the
        // restored model does not support, and `Agent::thinking_level`
        // promises the EFFECTIVE, clamped level. Re-applying the current value
        // is a no-op when it is still supported (the mutator only records and
        // emits on an effective change), so a recorded level simply wins over
        // it when one exists.
        let requested_level = if self.inner.thinking_pinned.load(Ordering::SeqCst) {
            None
        } else {
            recorded_thinking
        }
        .unwrap_or_else(|| self.inner.session.thinking_level());
        self.inner.session.set_thinking_level(requested_level).await;
        Ok(())
    }

    /// Point [`Agent::usage_totals`] at `totals` for the current session by
    /// offsetting the facade's monotonic counters.
    fn set_usage_totals(&self, totals: UsageSnapshot) {
        let state = self.inner.session.state();
        let mut offset = self
            .inner
            .usage_offset
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        offset.turns = totals.turns as i128 - state.turns as i128;
        offset.tokens = totals.total_tokens as i128 - state.tokens as i128;
    }

    /// Session-level usage totals across every prompt run of the CURRENT
    /// session.
    ///
    /// [`UsageSnapshot::turns`] counts model round-trips, not prompts: a
    /// prompt that calls a tool and then receives a final answer contributes
    /// two turns. A session switch restarts the totals
    /// ([`Agent::new_session`] / [`Agent::reset`]) or replaces them with the
    /// loaded history's totals ([`Agent::attach_session`] /
    /// [`Agent::continue_session`]).
    pub fn usage_totals(&self) -> UsageSnapshot {
        let state = self.inner.session.state();
        let offset = *self
            .inner
            .usage_offset
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let turns = (state.turns as i128 + offset.turns).max(0);
        let tokens = (state.tokens as i128 + offset.tokens).max(0);
        UsageSnapshot {
            turns: usize::try_from(turns).unwrap_or(usize::MAX),
            total_tokens: u64::try_from(tokens).unwrap_or(u64::MAX),
        }
    }

    /// How many of the OLDEST messages the ephemeral-history cap has dropped
    /// from the current store-less session (PIR-BIN-075); `0` for a persisted
    /// session and for a store-less one that never crossed a cap.
    ///
    /// This is the number `get_state` reports as `historyDroppedMessages`; a
    /// drop is also announced when it happens (an
    /// [`SdkEvent::HistoryTrimmed`] plus a `pir: warning: …` diagnostic). An
    /// app that sees a non-zero value is NOT holding the whole conversation —
    /// upstream `SessionManager.inMemory` would have kept all of it.
    pub fn history_trimmed_messages(&self) -> usize {
        self.inner.session.history_trimmed_messages()
    }

    /// The model currently in use (`provider` + `id` snapshot).
    pub fn model(&self) -> ModelRef {
        // `state()` also clones the session id/path strings; the model
        // accessor is enough for the two identity fields. (The full `Model`
        // clone remains inherent to `AgentSession::model`; a dedicated
        // identity accessor is the missing seam.)
        let model = self.inner.session.model();
        ModelRef {
            provider: model.provider,
            id: model.id,
        }
    }

    /// The thinking level currently in effect (the clamped, applied level —
    /// see [`Agent::set_thinking_level`]).
    ///
    /// # Examples
    ///
    /// ```no_run
    /// # async fn example() -> Result<(), pir_core::sdk::SdkError> {
    /// use pir_core::sdk::AgentBuilder;
    ///
    /// # let agent = AgentBuilder::new().no_session().build().await?;
    /// println!("{}", agent.thinking_level().wire_key());
    /// # Ok(())
    /// # }
    /// ```
    pub fn thinking_level(&self) -> pir_ai_types::ThinkingLevel {
        // `session.thinking_level()` reads just the level cell; `state()`
        // would clone the whole model snapshot for one `Copy` field.
        self.inner.session.thinking_level()
    }

    /// Switch the model for subsequent runs (upstream `types.ts`
    /// `AgentSession.setModel`): the change applies to the next prompt run
    /// and is recorded on the session branch when the model actually
    /// changes. The model must be resolvable from the same provider registry
    /// the agent was built with; the switch itself is validated by the
    /// session (a model change is always accepted, an unknown id simply
    /// never routes).
    ///
    /// The current thinking level is re-applied to the new model and clamped
    /// to what it supports (upstream `_getThinkingLevelForModelSwitch`), so
    /// `thinking_level()` reports the effective level after the switch (for
    /// example `off` when the new model does not reason).
    ///
    /// # Examples
    ///
    /// ```no_run
    /// # async fn example() -> Result<(), pir_core::sdk::SdkError> {
    /// use pir_core::sdk::AgentBuilder;
    ///
    /// # let agent = AgentBuilder::new().no_session().build().await?;
    /// # let other = pir_core::ai::providers::construction::model(
    /// #     pir_core::ai::providers::construction::ModelSpec {
    /// #         provider: "provider",
    /// #         id: "other-model",
    /// #         name: "other-model",
    /// #         api: "openai-completions",
    /// #         base_url: "http://localhost:11434/v1",
    /// #         context_window: 128_000,
    /// #         max_tokens: 8_192,
    /// #         input: vec!["text"],
    /// #     },
    /// # );
    /// agent.set_model(other).await?;
    /// assert_eq!(agent.model().id, "other-model");
    /// # Ok(())
    /// # }
    /// ```
    pub async fn set_model(&self, model: pir_ai_types::Model) -> Result<(), SdkError> {
        self.inner
            .session
            .set_model(model)
            .await
            .map_err(SdkError::from_anyhow)?;
        // Upstream `AgentSession.setModel` re-applies the thinking level for
        // the new model (its `_getThinkingLevelForModelSwitch`), so switching
        // from a reasoning model to one that does not reason clamps the
        // effective level to `off` instead of leaving the previous level
        // active. Without this, `Agent::thinking_level` kept reporting a level
        // the current model does not support.
        let current = self.inner.session.thinking_level();
        self.inner.session.set_thinking_level(current).await;
        // An explicit runtime switch is a pin: a later attach must not
        // replace it with the attached session's recorded model.
        self.inner.model_pinned.store(true, Ordering::SeqCst);
        Ok(())
    }

    /// Set the thinking level for subsequent runs (upstream `types.ts`
    /// `AgentSession.setThinkingLevel`); returns the effective level after
    /// clamping to what the current model supports (`off` for non-reasoning
    /// models).
    ///
    /// # Examples
    ///
    /// ```no_run
    /// # async fn example() -> Result<(), pir_core::sdk::SdkError> {
    /// use pir_core::ai::types::ThinkingLevel;
    /// use pir_core::sdk::AgentBuilder;
    ///
    /// # let agent = AgentBuilder::new().no_session().build().await?;
    /// let effective = agent.set_thinking_level(ThinkingLevel::High).await?;
    /// assert_eq!(agent.thinking_level(), effective);
    /// # Ok(())
    /// # }
    /// ```
    pub async fn set_thinking_level(
        &self,
        level: pir_ai_types::ThinkingLevel,
    ) -> Result<pir_ai_types::ThinkingLevel, SdkError> {
        let effective = self.inner.session.set_thinking_level(level).await;
        // An explicit runtime switch is a pin: a later attach must not
        // replace it with the attached session's recorded level.
        self.inner.thinking_pinned.store(true, Ordering::SeqCst);
        Ok(effective)
    }

    /// Switch the session's mode through the `mode` builtin's slash command
    /// (`/mode <label>`), returning its display text.
    ///
    /// `None` or `Some("normal")` returns to the baseline. The command itself
    /// validates the label against the modes the loaded plugins define and
    /// applies the definition's prompt, tool fence and settle gate; this method
    /// adds no second path. Fails when no `builtin:mode` host is loaded.
    ///
    /// # Examples
    ///
    /// ```no_run
    /// # async fn example() -> Result<(), pir_core::sdk::SdkError> {
    /// # let agent = pir_core::sdk::AgentBuilder::new()
    /// #     .no_session()
    /// #     .build()
    /// #     .await?;
    /// agent.set_mode(Some("foreman")).await?;
    /// assert_eq!(agent.current_mode().as_deref(), Some("foreman"));
    /// # Ok(())
    /// # }
    /// ```
    pub async fn set_mode(
        &self,
        label: Option<&str>,
    ) -> Result<crate::extensions::CommandOutcome, SdkError> {
        self.dispatch_command("mode", label.unwrap_or("normal"))
            .await
    }

    /// The session's active mode label: `"normal"` for the baseline, otherwise
    /// the label exactly as its plugin registered it (so the value can be
    /// handed straight back to [`Agent::set_mode`]).
    ///
    /// Read from the mode host's status cell (the same cell the TUI band
    /// renders), so it reports what the gate is actually enforcing rather than
    /// a cached SDK copy. `None` when no plugin host is attached or the host
    /// has no `builtin:mode` plugin — nothing owns a mode then.
    pub fn current_mode(&self) -> Option<String> {
        let host = self.inner.session.plugin_host()?;
        // The mode host publishes `MODE: <UPPERCASE LABEL>` only while a
        // plugin-defined mode is active; the baseline has no cell. So an
        // absent cell means "normal" — but only once a mode host is known to
        // be loaded, which is what its `/mode` command proves. Without it no
        // plugin owns a mode and there is nothing to report.
        let has_mode_host = self
            .inner
            .session
            .native_plugin_command_specs()
            .iter()
            .any(|(name, _)| name == "mode");
        if !has_mode_host {
            return None;
        }
        let badge = host
            .statuses()
            .into_iter()
            .find(|(key, _)| key == "mode")
            .map(|(_, text)| text);
        let Some(badge) = badge else {
            return Some("normal".to_owned());
        };
        let Some(label) = badge.strip_prefix("MODE: ") else {
            // The cell belongs to a plugin that is not the mode host (a
            // foreign writer on the same key); the mode host published no
            // mode, so the baseline stands.
            return Some("normal".to_owned());
        };
        // The badge is upper-cased for display; the registry holds the
        // label's real spelling, which is what `/mode` accepts.
        let registry = host.current_mode_registry();
        Some(
            registry
                .labels()
                .into_iter()
                .find(|candidate| candidate.to_ascii_uppercase() == label)
                .unwrap_or(label)
                .to_owned(),
        )
    }

    /// Names of the native (Rust backend) plugin slash commands registered
    /// on the session's plugin host, with their registry descriptions:
    /// `(invocation name, description)` pairs, sorted by name. Both the plain
    /// name and the deduped `name:2`/`name:3` invocation spellings are
    /// included. JS-extension commands are not listed here (the SDK has no
    /// extension command registry surface); builtins such as `/todos`,
    /// `/phone-start`, and `/mcp` are.
    ///
    /// This is the SDK counterpart of the TUI's native-command snapshot; feed
    /// a name to [`Agent::dispatch_command`] to run it.
    pub fn commands(&self) -> Vec<(String, Option<String>)> {
        self.inner.session.native_plugin_command_specs()
    }

    /// Dispatch one native plugin slash command by name through the session's
    /// plugin host (upstream `PluginHost::dispatch_command`): a Rust command
    /// runs natively, anything else falls back to the JS runtime.
    ///
    /// The outcome maps the way print mode's command path maps it: native
    /// commands return their display text through
    /// [`CommandOutcome::error`](crate::extensions::CommandOutcome::error)
    /// even when `ok` is true (the `/todos` list, `/phone-start`'s URL), so
    /// callers report that text for both success and failure.
    ///
    /// Fails when no plugin registers `name` (the same "not registered"
    /// error the TUI's worker reports).
    pub async fn dispatch_command(
        &self,
        name: &str,
        args: &str,
    ) -> Result<crate::extensions::CommandOutcome, SdkError> {
        self.inner
            .session
            .dispatch_plugin_command(name, args)
            .await
            .map_err(SdkError::from_anyhow)
    }

    /// The transcript as the session sees it (upstream `session.messages`):
    /// the current branch projection for persisted sessions, the in-memory
    /// history for ephemeral ones.
    ///
    /// This is a whole-history read, so it widens a PAGED session (a huge
    /// file: [`Agent::attach_session`] opens tail-first) to full residency and
    /// returns the complete branch projection. Note that this does not merge
    /// sibling branches: rows another writer appended to a different leaf stay
    /// on disk and out of the result.
    ///
    /// Widening is the opposite trade-off from paged mode, so a host that only
    /// needs the newest messages should walk the prefix with
    /// [`Agent::transcript_cursor`] / [`Agent::older_transcript_messages`],
    /// which stream one bounded page at a time and leave the session paged.
    pub async fn transcript(&self) -> Vec<pir_ai_types::Message> {
        self.inner.session.transcript().await
    }

    /// Whether the attached session holds only a resident tail window (a
    /// large session opened by [`Agent::attach_session`] /
    /// [`Agent::continue_session`]).
    pub async fn is_paged_session(&self) -> bool {
        match self.inner.session.session_manager() {
            Some(manager) => manager.lock().await.is_paged(),
            None => false,
        }
    }

    /// The paged-open window of the attached session, or `None` when the whole
    /// transcript is resident.
    ///
    /// Complements [`Agent::is_paged_session`] for consumers that size their
    /// "load older" affordance: [`SessionManager::paged_window`] reports the
    /// resident window's start byte, the file length at open, and how many
    /// entries stayed on disk. Reading it never widens the session; walk the
    /// disk side with [`Agent::transcript_cursor`] /
    /// [`Agent::older_transcript_messages`].
    pub async fn paged_window(&self) -> Option<crate::session_manager::PagedWindow> {
        match self.inner.session.session_manager() {
            Some(manager) => manager.lock().await.paged_window(),
            None => None,
        }
    }

    /// The cursor [`Agent::older_transcript_messages`] continues from: the
    /// oldest resident entry of a paged session, `None` otherwise.
    pub async fn transcript_cursor(&self) -> Option<u64> {
        self.inner.session.older_transcript_cursor().await
    }

    /// ONE OLDER page of a PAGED session's skipped transcript prefix, in
    /// branch-projection form, plus the cursor to continue from.
    ///
    /// `cursor` comes from [`Agent::transcript_cursor`] (or the continuation
    /// cursor a previous call returned) and moves strictly older with every
    /// call. `None` means "not a paged session" or "reached the file start".
    /// The page is parsed with the caller's byte/entry caps, so reading the
    /// whole transcript never requires it resident at once.
    pub async fn older_transcript_messages(
        &self,
        cursor: u64,
        max_bytes: usize,
        max_entries: usize,
    ) -> Result<Option<(Vec<pir_ai_types::Message>, u64)>, SdkError> {
        self.inner
            .session
            .older_transcript_messages(cursor, max_bytes, max_entries)
            .await
            .map_err(SdkError::from_anyhow)
    }

    /// Ask the session manager to parse the older page at `cursor` on a
    /// background thread and keep it in its bounded page cache, so a following
    /// [`Agent::older_transcript_messages`] is a cache hit. Returns whether a
    /// prefetch was started; repeated calls for the same cursor/caps are
    /// deduped. Mirrors the TUI's near-top scroll trigger for embedders.
    pub async fn prefetch_older_page(
        &self,
        cursor: u64,
        max_bytes: usize,
        max_entries: usize,
    ) -> bool {
        self.inner
            .session
            .prefetch_older_transcript(cursor, max_bytes, max_entries)
            .await
    }

    /// [`Agent::older_transcript_messages`] with the session layer's default
    /// page caps ([`crate::session_manager::DEFAULT_TAIL_PAGE_BYTES`] /
    /// [`crate::session_manager::DEFAULT_TAIL_PAGE_ENTRIES`]) — the same caps
    /// the tail-first open uses, so "load older" pages match the resident
    /// window size. Pass explicit caps to
    /// [`Agent::older_transcript_messages`] when the consumer wants a
    /// different granularity; the paging itself stays in `SessionManager`.
    pub async fn next_older_page(
        &self,
        cursor: u64,
    ) -> Result<Option<(Vec<pir_ai_types::Message>, u64)>, SdkError> {
        self.older_transcript_messages(
            cursor,
            crate::session_manager::DEFAULT_TAIL_PAGE_BYTES,
            crate::session_manager::DEFAULT_TAIL_PAGE_ENTRIES,
        )
        .await
    }

    /// [`Agent::transcript_json`] over ONE OLDER page of a paged session's
    /// skipped prefix: the same `AgentMessage` JSON shape, plus the cursor to
    /// continue from.
    ///
    /// [`Agent::transcript_json`] returns the resident window of a paged
    /// session (the whole transcript otherwise), so a JSON consumer — an RPC
    /// mirror, an export, a language binding — needs this companion to reach
    /// the skipped prefix without widening the session. Semantics match
    /// [`Agent::older_transcript_messages`] exactly (`None` when the session
    /// is not paged or the cursor is the file start; the returned cursor
    /// moves strictly older).
    pub async fn older_transcript_json(
        &self,
        cursor: u64,
        max_bytes: usize,
        max_entries: usize,
    ) -> Result<Option<(Vec<serde_json::Value>, u64)>, SdkError> {
        let page = self
            .older_transcript_messages(cursor, max_bytes, max_entries)
            .await?;
        Ok(page.map(|(messages, next)| {
            let json = messages
                .iter()
                .map(|message| serde_json::to_value(message).unwrap_or(serde_json::Value::Null))
                .collect();
            (json, next)
        }))
    }

    /// [`Agent::transcript_json`] serialized to the upstream `AgentMessage` JSON
    /// shape.
    ///
    /// A PAGED session returns its resident window here, exactly like
    /// [`Agent::transcript`]; walk the skipped prefix with
    /// [`Agent::transcript_cursor`] / [`Agent::older_transcript_json`] (or
    /// [`Agent::older_transcript_messages`] for typed messages).
    pub async fn transcript_json(&self) -> Vec<serde_json::Value> {
        self.inner.session.transcript_json().await
    }

    /// The in-memory transcript of an ephemeral (no-session-storage) agent:
    /// every user, assistant, and tool-result message appended so far, in run
    /// order. Returns an empty vector for a persisted session — read
    /// [`Agent::transcript`] there.
    pub async fn ephemeral_transcript(&self) -> Vec<pir_ai_types::Message> {
        self.inner.session.ephemeral_transcript().await
    }

    /// Aggregate token/cost/message totals over the whole session (upstream
    /// `getSessionStats`), including history compaction removed.
    ///
    /// PAGED sessions (a huge file opened tail-first): this does NOT widen the
    /// session. The skipped prefix is streamed entry by entry
    /// ([`SessionManager::for_each_prefix_entry`], bounded memory) and folded
    /// into the same totals the resident window contributes, so the numbers
    /// match a full load without ever requiring the whole transcript resident.
    ///
    /// The prefix scan reads the session file, so on a paged session this
    /// call performs blocking file IO on the caller's task (bounded memory,
    /// but not offloaded), and it runs while the session's storage lock is
    /// held: the snapshot of the paged window and the bytes it names must
    /// stay consistent against a concurrent rewrite (compaction/live-trim
    /// replace the file). A host on a latency-sensitive async task should
    /// call it from a blocking context for a pathologically large history.
    pub async fn session_stats(&self) -> SessionStats {
        let Some(manager) = self.inner.session.session_manager() else {
            return self.inner.session.session_stats().await;
        };
        // Stream the skipped prefix in one consistent snapshot: the storage
        // lock is held for the whole scan, because the byte offsets of the
        // paged prefix and the file contents they point at must not change
        // (a concurrent rewrite would desynchronize them).
        let prefix = {
            let manager = manager.lock().await;
            if manager.is_paged() {
                let mut stats = SessionStats {
                    session_file: self
                        .inner
                        .session
                        .session_path()
                        .map(|path| path.to_string_lossy().into_owned()),
                    session_id: self.inner.session.session_id().unwrap_or_default(),
                    user_messages: 0,
                    assistant_messages: 0,
                    tool_calls: 0,
                    tool_results: 0,
                    total_messages: 0,
                    tokens: crate::agent_session::SessionTokens::default(),
                    cost: 0.0,
                    context_usage: None,
                    // Persisted-session path: the ephemeral cap never applies
                    // (PIR-BIN-075), so this stays 0 and the wire shape is
                    // unchanged.
                    history_dropped_messages: 0,
                };
                let _ = manager.for_each_prefix_entry(|entry| {
                    fold_entry_stats(&mut stats, &entry);
                });
                Some(stats)
            } else {
                None
            }
        };
        let mut stats = self.inner.session.session_stats().await;
        if let Some(prefix) = prefix {
            stats.user_messages += prefix.user_messages;
            stats.assistant_messages += prefix.assistant_messages;
            stats.tool_calls += prefix.tool_calls;
            stats.tool_results += prefix.tool_results;
            stats.total_messages += prefix.total_messages;
            stats.tokens.input = stats.tokens.input.saturating_add(prefix.tokens.input);
            stats.tokens.output = stats.tokens.output.saturating_add(prefix.tokens.output);
            stats.tokens.cache_read = stats
                .tokens
                .cache_read
                .saturating_add(prefix.tokens.cache_read);
            stats.tokens.cache_write = stats
                .tokens
                .cache_write
                .saturating_add(prefix.tokens.cache_write);
            stats.tokens.total = stats
                .tokens
                .input
                .saturating_add(stats.tokens.output)
                .saturating_add(stats.tokens.cache_read)
                .saturating_add(stats.tokens.cache_write);
            stats.cost += prefix.cost;
        }
        stats
    }

    /// Context-window usage of the current transcript (upstream
    /// `getContextUsage`), or `None` when the model reports no window.
    pub async fn context_usage(&self) -> Option<ContextUsage> {
        self.inner.session.context_usage().await
    }

    /// Drop every queued steering/follow-up message (upstream `clearQueue`)
    /// and report what was dropped.
    pub async fn clear_queue(&self) -> ClearedQueue {
        self.inner.session.clear_queue().await
    }

    /// Every queued-but-not-yet-delivered message, as
    /// `(steering, follow_up)` in queue order (upstream
    /// `peekQueuedMessages`; peek semantics, nothing is drained).
    pub async fn queued_messages(&self) -> (Vec<String>, Vec<String>) {
        (
            self.inner.session.get_steering_messages().await,
            self.inner.session.get_follow_up_messages().await,
        )
    }

    /// The queued-but-not-yet-delivered steering messages, in queue order
    /// (peek semantics: nothing is drained).
    pub async fn steering_messages(&self) -> Vec<String> {
        self.inner.session.get_steering_messages().await
    }

    /// The queued-but-not-yet-delivered follow-up messages, in queue order
    /// (peek semantics: nothing is drained).
    pub async fn follow_up_messages(&self) -> Vec<String> {
        self.inner.session.get_follow_up_messages().await
    }

    /// The live steering queue mode (upstream `session.steeringMode`).
    pub fn steering_mode(&self) -> SteeringMode {
        self.inner.session.steering_mode()
    }

    /// Set the steering queue mode (upstream `setSteeringMode`); applies from
    /// the next drain on, including inside a running prompt.
    pub fn set_steering_mode(&self, mode: SteeringMode) {
        self.inner.session.set_steering_mode(mode);
    }

    /// The live follow-up queue mode (upstream `session.followUpMode`).
    pub fn follow_up_mode(&self) -> FollowUpMode {
        self.inner.session.follow_up_mode()
    }

    /// Set the follow-up queue mode (upstream `setFollowUpMode`).
    pub fn set_follow_up_mode(&self, mode: FollowUpMode) {
        self.inner.session.set_follow_up_mode(mode);
    }

    /// Wait until the agent is idle (upstream `AgentSession.waitForIdle`).
    ///
    /// M13: upstream `isIdle` is `!isAgentRunActive && !isCompacting`, and
    /// `waitForIdle` awaits that predicate. Waiting only on `is_streaming()`
    /// let the call resolve while a MANUAL compaction still owned the session
    /// (`compact()` claims it without setting the streaming flag), so a caller
    /// that waited before switching sessions or reading usage could race the
    /// compaction's transcript append. Returns immediately when already idle.
    pub async fn wait_for_idle(&self) {
        while self.is_streaming() || self.is_compacting() {
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
    }

    /// Shut the agent down: abort any in-flight run and every background tool
    /// call, wait for the run to settle (bounded — a run wedged inside a tool
    /// that ignores the abort signal fails the shutdown with
    /// [`SdkError::Other`] instead of hanging forever), mark the agent shut
    /// down (later prompts are rejected), and tear the session's plugin
    /// surface down through [`AgentSession::shutdown`] /
    /// [`crate::plugins::PluginHost::shutdown`]: every builtin and inline
    /// plugin (including the ones from `extension_paths`) gets
    /// `session_shutdown {reason: "quit"}` and its `on_shutdown` hook exactly
    /// once, and the JS extension runtime emits the same event to its handlers
    /// before its actor thread exits. This is the explicit teardown; `Drop`
    /// performs no async work (channels and the session close naturally when
    /// the last handle is dropped).
    pub async fn shutdown(&self) -> Result<(), SdkError> {
        self.inner.shut_down.store(true, Ordering::SeqCst);
        // A detached background call outlives its turn, never its session.
        self.inner.session.abort_all_background();
        self.abort();
        // A manual compaction is not a prompt run (`is_streaming()` stays
        // false) but it still owns the session and the summarizer stream:
        // tearing the plugin surface down under it is the same race a run
        // would be. `abort()` above already signalled it (SESSION_COMPACTING is
        // one of the states it records the request for).
        //
        // `wait_until_idle_timeout` covers both states with one deadline and
        // a `Notify` wakeup per release, so teardown does not poll.
        let settled = self
            .inner
            .session
            .wait_until_idle_timeout(SHUTDOWN_SETTLE_TIMEOUT)
            .await;
        // The session owns the ONE teardown path: it emits
        // `session_shutdown` to the native plugins, runs every `on_shutdown`
        // hook exactly once (the `PluginHost` one-shot guard), and reaches
        // builtins instantiated from `extension_paths`. Plugin hook failures
        // are diagnosed there; a timed-out settle still tears down first.
        self.inner.session.shutdown().await;
        if settled {
            Ok(())
        } else {
            Err(SdkError::Other(format!(
                "shutdown timed out after {}s: the in-flight run or compaction did not settle",
                SHUTDOWN_SETTLE_TIMEOUT.as_secs()
            )))
        }
    }
}

/// Metadata for one tool the agent can use or declare (the snapshot
/// [`Agent::tools`] returns).
#[derive(Debug, Clone, PartialEq)]
pub struct ToolInfo {
    /// Tool name as the model sees it.
    pub name: String,
    /// Model-facing description.
    pub description: String,
    /// JSON Schema of the tool's parameters, when it declares one.
    pub parameters: Option<serde_json::Value>,
}

/// Usage totals across the session's prompt runs.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct UsageSnapshot {
    /// Loop turns executed, i.e. model round-trips across every prompt run —
    /// not the number of prompts. One prompt that calls a tool and then gets
    /// a final answer counts as two turns.
    pub turns: usize,
    /// Total tokens reported by assistant usage records so far.
    pub total_tokens: u64,
}

/// The model currently backing an agent.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ModelRef {
    /// Provider id (`openai`, `anthropic`, a custom id, ...).
    pub provider: String,
    /// Model id within the provider.
    pub id: String,
}

impl std::fmt::Display for ModelRef {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(formatter, "{}/{}", self.provider, self.id)
    }
}

mod stats;
#[allow(unused_imports)] // glob re-export keeps each item's own visibility
pub use stats::*;
mod stream;
#[allow(unused_imports)] // glob re-export keeps each item's own visibility
pub use stream::*;
