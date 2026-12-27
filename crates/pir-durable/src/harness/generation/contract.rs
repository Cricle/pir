use super::*;

// ─── Seams ──────────────────────────────────────────────────────────────────

/// Resolve the conversation's agent (upstream `runtime.agent(context)`).
///
/// The implementation applies the registry snapshot and the resolved settings
/// to the committed `pi.agent` value with
/// [`resolve_agent`](crate::harness::agent::resolve_agent).
pub trait AgentSource: Send + Sync {
    /// Resolve `state` into the agent this request runs with.
    fn resolve(&self, conversation: ConversationId, state: &JsonObject) -> Agent;
}

/// Model lookup and streaming (upstream `runtime.models`).
pub trait GenerationModels: Send + Sync {
    /// The model behind a provider/model pair, when the catalog knows it.
    fn get_model(&self, provider: &str, model_id: &str) -> Option<Model>;

    /// Stream one request (upstream `models.streamSimple`).
    ///
    /// Implementations must encode provider failures as an error terminal
    /// event, never a panic.
    fn stream(
        &self,
        model: &Model,
        context: Arc<ApiContext>,
        options: StreamOptions,
    ) -> AssistantMessageEventStream;

    /// The deferred-response poller, when the host has one.
    ///
    /// This is the open seam: `Provider` has no `fetch_deferred` /
    /// `cancel_deferred` yet, so the default is `None` and the `poll` phase
    /// fails with a documented message.
    fn deferred(&self) -> Option<Arc<dyn DeferredPoll>> {
        None
    }
}

/// Fetch and cancel a provider's deferred response (upstream
/// `models.fetchDeferred` / `models.cancelDeferred`).
pub trait DeferredPoll: Send + Sync {
    /// Fetch the terminal message for `handle`.
    fn fetch<'a>(
        &'a self,
        model: &'a Model,
        handle: &'a DeferredHandle,
    ) -> HarnessFuture<'a, AssistantMessage>;

    /// Cancel a deferred response the run no longer needs.
    fn cancel<'a>(&'a self, model: &'a Model, handle: &'a DeferredHandle) -> HarnessFuture<'a, ()>;
}

/// The task-shaped fields of one [`GenerationStore::create_task`] request
/// (upstream `tx.createTask`'s per-task arguments): the installed task kind,
/// its input, the owning task, and the background flag.
#[derive(Clone, Debug, PartialEq)]
pub struct TaskDraft<'a> {
    /// The installed task kind name (`catalogue.task(kind)` resolves it).
    pub kind: &'a str,
    /// The task's input value.
    pub input: Value,
    /// The owning task; `None` creates a conversation-owned task.
    pub owner: Option<TaskId>,
    /// Whether the task is created in the background.
    pub background: bool,
}

/// The harness writes and committed reads one generation phase needs.
///
/// `*_in` methods run inside the generation's own commit and **must stage into
/// `tx`**; the others are committed reads and must never be called from inside
/// a commit callback (they go through the session line).
pub trait GenerationStore: Send + Sync {
    /// The committed value of one conversation document; a missing document
    /// reads as its definition's initial value.
    fn document<'a>(
        &'a self,
        conversation: ConversationId,
        kind: DocumentKind,
    ) -> HarnessFuture<'a, JsonObject>;

    /// The document's value inside `tx` (read-your-writes), falling back to
    /// the committed value.
    fn document_in(
        &self,
        tx: &Transaction,
        conversation: ConversationId,
        kind: DocumentKind,
    ) -> Result<JsonObject, String>;

    /// Stage one conversation document in `tx` (upstream `tx.doc`).
    fn stage_document(
        &self,
        tx: &mut Transaction,
        conversation: ConversationId,
        kind: DocumentKind,
        value: JsonObject,
    ) -> Result<(), String>;

    /// Append one entry in `tx` and return its committed record (upstream
    /// `tx.appendEntry`).
    fn append_entry<'a>(
        &'a self,
        tx: &'a mut Transaction,
        conversation: ConversationId,
        draft: EntryDraft,
        by_task: TaskId,
    ) -> HarnessFuture<'a, EntryRecord>;

    /// Create a task in `tx` (upstream `tx.createTask`); `draft.owner` names
    /// the owning task, `None` a conversation-owned one.
    fn create_task<'a>(
        &'a self,
        catalogue: &'a TaskCatalogue,
        tx: &'a mut Transaction,
        conversation: ConversationId,
        draft: TaskDraft<'a>,
    ) -> HarnessFuture<'a, TaskId>;

    /// The conversation's newest visible entry (upstream
    /// `tx.scanEntries({conversationId}, 1)`).
    fn latest_entry(&self, conversation: ConversationId) -> HarnessFuture<'_, Option<EntryId>>;

    /// The newest visible head marker's `head` (upstream `tx.latestHeadMarker`).
    fn latest_head(&self, conversation: ConversationId) -> HarnessFuture<'_, Option<EntryId>>;

    /// The derived model context at `at` (the current context when absent).
    fn context(
        &self,
        conversation: ConversationId,
        at: Option<EntryId>,
    ) -> HarnessFuture<'_, ContextView>;

    /// One entry by id (upstream `runtime.entry(kind, id)`).
    fn entry(&self, id: EntryId) -> HarnessFuture<'_, Option<EntryRecord>>;
}

/// `createCompaction` (upstream `harness/compaction.ts`).
///
/// The implementation creates a `pi.compaction` task with the ownership and
/// `background` flag [`compaction::compaction_ownership`] returns, and lists
/// [`compaction::compaction_status_of`] in `pi.live.compactions` — all staged
/// into `tx`.
pub trait CompactionTasks: Send + Sync {
    /// Create one compaction task, staged into `tx`.
    fn create<'a>(
        &'a self,
        catalogue: &'a TaskCatalogue,
        tx: &'a mut Transaction,
        conversation: ConversationId,
        reason: CompactionReason,
        owner: Option<TaskId>,
    ) -> HarnessFuture<'a, TaskId>;
}

/// Post-tools controls a tool result requested (upstream `ToolControl`).
#[derive(Clone, Debug, Default, PartialEq)]
pub struct ToolControl {
    /// Every tool of the round asked to end the run.
    pub terminate: bool,
    /// Tools that become available after the round.
    pub add_tools: Vec<String>,
    /// Content of a user message handed to a fresh context (the last one in
    /// call order wins).
    pub handoff: Option<Vec<ContentBlock>>,
}

/// The tool lane's helpers (upstream `harness/tool.ts`).
pub trait ToolTasks: Send + Sync {
    /// The control a completed model-issued call requested, if any (upstream
    /// `outcome.result.kind !== "nested"`).
    fn control(&self, outcome: &TaskOutcome) -> Option<ToolControl>;

    /// Append a harness-error result for a call that never ran (upstream
    /// `appendToolResult` with `harnessError`), staged into `tx`.
    fn append_error<'a>(
        &'a self,
        tx: &'a mut Transaction,
        conversation: ConversationId,
        call: &'a ToolCall,
        reason: &'a str,
        message: &'a str,
        timestamp: i64,
    ) -> HarnessFuture<'a, EntryId>;

    /// Add tools the round loaded (upstream `addTools`), staged into `tx`.
    fn add_tools<'a>(
        &'a self,
        tx: &'a mut Transaction,
        conversation: ConversationId,
        names: &'a [String],
    ) -> HarnessFuture<'a, ()>;
}

/// Extension hooks of the generation task (upstream `GenerationHooks`).
pub trait GenerationHooks: Send + Sync {
    /// Before every request attempt; a returned list replaces the messages for
    /// that request only.
    fn before_request(&self, _messages: Vec<Message>) -> HookFuture<'_, Option<Vec<Message>>> {
        Box::pin(async { None })
    }

    /// Every terminal provider message, before classification.
    fn after_response(&self, _message: &AssistantMessage) -> HookFuture<'_, ()> {
        Box::pin(async {})
    }

    /// A final answer; returned content continues the run with that user
    /// message.
    fn on_yield(&self, _message: &AssistantMessage) -> HookFuture<'_, Option<Vec<ContentBlock>>> {
        Box::pin(async { None })
    }

    /// After every tool of the round is terminal.
    fn after_tools(&self, _assistant: EntryId, _results: Vec<EntryId>) -> HookFuture<'_, ()> {
        Box::pin(async {})
    }
}

/// The no-op hook set.
#[derive(Clone, Copy, Debug, Default)]
pub struct NoGenerationHooks;

impl GenerationHooks for NoGenerationHooks {}

/// Everything a `pi.generation` task needs from the host.
///
/// The foreman wires one instance per harness and installs
/// [`generation_task`] in the scheduler catalogue.
pub struct GenerationHarness {
    /// Resolved settings, read at each use (upstream `runtime.settings`).
    pub settings: Arc<dyn Fn() -> Settings + Send + Sync>,
    /// Commit-time writes and committed reads.
    pub store: Arc<dyn GenerationStore>,
    /// Agent resolution from `pi.agent`.
    pub agent: Arc<dyn AgentSource>,
    /// Model lookup and streaming.
    pub models: Arc<dyn GenerationModels>,
    /// Extension hooks.
    pub hooks: Arc<dyn GenerationHooks>,
    /// `createCompaction`; absent disables threshold and overflow compaction.
    pub compaction: Option<Arc<dyn CompactionTasks>>,
    /// The tool lane; absent faults a round that offers any tool.
    pub tools: Option<Arc<dyn ToolTasks>>,
}

impl std::fmt::Debug for GenerationHarness {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("GenerationHarness")
            .field("has_compaction", &self.compaction.is_some())
            .field("has_tools", &self.tools.is_some())
            .finish_non_exhaustive()
    }
}

// ─── Definition ─────────────────────────────────────────────────────────────

/// Build the executable `pi.generation` definition.
#[must_use]
pub fn generation_task(harness: Arc<GenerationHarness>) -> Task {
    macro_rules! phase {
        ($name:literal, $run:ident) => {{
            let harness = harness.clone();
            phase_handler(move |task, runtime, context| {
                let harness = harness.clone();
                Box::pin(async move { $run(&harness, task, runtime, context).await })
            })
        }};
    }

    let abort_harness = harness.clone();
    define_task(GENERATION_TASK_NAME, GENERATION_VERSION, |_input| {
        initial_checkpoint()
    })
    .phase("prepare", phase!("prepare", prepare))
    .phase("request", phase!("request", request))
    .phase("retry", phase!("retry", retry))
    .phase("poll", phase!("poll", poll))
    .phase("tools", phase!("tools", tools))
    .abort(phase_handler(move |task, runtime, context| {
        let harness = abort_harness.clone();
        Box::pin(async move { abort(&harness, task, runtime, context).await })
    }))
    .build()
    .expect("the pi.generation definition is valid")
}
