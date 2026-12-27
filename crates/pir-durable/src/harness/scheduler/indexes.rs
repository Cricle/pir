use super::*;

// ─── Scheduler state ────────────────────────────────────────────────────────

/// Every index the scheduler keeps in memory.
///
/// Upstream's `#live`, `#settled`, `#edges`, `#below`, `#roots`, `#unloaded`,
/// `#intent`, `#runnable`, `#waiters`, `#sleeping`, `#finalizeChecks`,
/// `#failFastChecks`, `#abandoned`, `#parkedTasks` and `#invocations`.
#[derive(Debug, Default)]
pub struct Indexes {
    /// Committed non-terminal tasks.
    ///
    /// Shared so a publication keeps one copy of the record (the payloads are
    /// large), and readers that only inspect a record share it instead of
    /// cloning it. The map is the sole owner of live records: if it holds the
    /// last `Arc`, the record dies when the task leaves `live` / settles.
    pub live: BTreeMap<TaskId, Arc<TaskRecord>>,
    /// Ownership fields of terminal tasks that are ancestors of live work, so
    /// walks pass through them. [`relist`] drops an entry once the task has no
    /// live descendant left; the map is therefore bounded by live owner chains,
    /// not by the number of ended tasks. See invariant 9 in the module docs.
    pub settled: HashMap<TaskId, TaskNode>,
    /// Owner task of each known conversation; `None` for an ownerless one.
    pub edges: HashMap<ConversationId, Option<TaskId>>,
    /// The tree downward around live work.
    pub below: HashMap<Node, BTreeSet<Node>>,
    /// Ownerless conversations with work below them.
    pub roots: BTreeSet<ConversationId>,
    /// Known tasks whose chain above may not be loaded.
    pub unloaded: BTreeSet<TaskId>,
    /// Live tasks with cancellation intent (abort mark or held non-`completed`
    /// outcome).
    pub intent: BTreeSet<TaskId>,
    /// Live tasks that are not `completing`: reservation candidates.
    pub runnable: BTreeSet<TaskId>,
    /// Live waiting tasks by each task in their `on`.
    pub waiters: HashMap<TaskId, BTreeSet<TaskId>>,
    /// Sleeping live tasks, due or not.
    pub sleeping: BTreeSet<TaskId>,
    /// `completing` tasks the next finalize pass checks.
    pub finalize_checks: BTreeSet<TaskId>,
    /// `failFast` waiters the next reconcile checks.
    pub fail_fast_checks: BTreeSet<TaskId>,
    /// Live `abandonOnRestart` tasks found at open, marked by the first pass.
    pub abandoned: BTreeSet<TaskId>,
    /// Tasks a pass left out as parked.
    pub parked: BTreeSet<TaskId>,
    /// The one live invocation per task.
    pub invocations: HashMap<TaskId, Arc<Invocation>>,
    /// The definition identity that failed to migrate, per task, and its error.
    pub failed_migrations: HashMap<TaskId, (usize, String)>,
    /// Tasks resumed by this process (open's recovery).
    pub resumed: BTreeSet<TaskId>,
    /// A cascade of abort marks is pending.
    pub cascade_pending: bool,
    /// A reconcile pass is scheduled.
    pub reconcile_scheduled: bool,
    /// Whether scheduling is enabled.
    pub enabled: bool,
    /// Whether close began.
    pub closing: bool,
    /// Whether a reservation pass is due.
    pub dirty: bool,
    /// Whether a drain loop is running.
    pub draining: bool,
}

impl Indexes {
    /// A live task, if it is still live.
    #[must_use]
    pub fn live(&self, id: TaskId) -> Option<&Arc<TaskRecord>> {
        self.live.get(&id)
    }
}

// ─── Await registry ─────────────────────────────────────────────────────────

/// One registered task waiter: its cancellation token and reply channel.
pub(crate) type TaskWaiter = (u64, oneshot::Sender<Result<Arc<TaskRecord>, StorageError>>);
/// One registered idle waiter: its token, scope and reply channel.
pub(crate) type IdleWaiter = (
    u64,
    Option<ConversationId>,
    oneshot::Sender<Result<(), StorageError>>,
);

// ─── Shared scheduler ───────────────────────────────────────────────────────

/// The facts [`SchedulerInner::track`] and `observe` read of the record a
/// publication replaces.
///
/// Holding a borrow of the live record is impossible across `track`'s `&mut
/// Indexes`, and cloning the whole [`TaskRecord`] would copy its input and
/// checkpoint payloads on every committed change. These fields are all either
/// caller reads, and only the (small, usually empty) wait list is allocated.
#[derive(Clone, Debug, Default)]
pub(crate) struct PriorRecord {
    /// Whether the record was terminal.
    pub(crate) terminal: bool,
    /// Whether its state was a `Waiting` state and, if so, what it waits for.
    pub(crate) waiting_on: Vec<TaskId>,
    /// Whether the task carried a durable abort mark.
    pub(crate) abort_requested: bool,
    /// Whether the mark carried a reason.
    pub(crate) abort_reason: bool,
    /// Whether the state was `Completing`.
    pub(crate) completing: bool,
    /// Whether the state was `Waiting` (any policy).
    pub(crate) waiting: bool,
    /// Whether the state carried a failed outcome.
    pub(crate) failed: bool,
}

impl PriorRecord {
    pub(crate) fn of(record: &TaskRecord) -> Self {
        let (waiting, waiting_on) = match &record.state {
            TaskState::Waiting { on, .. } => (true, on.clone()),
            _ => (false, Vec::new()),
        };
        Self {
            terminal: record.state.is_terminal(),
            waiting_on,
            abort_requested: record.abort_requested,
            abort_reason: record.abort_reason.is_some(),
            completing: matches!(record.state, TaskState::Completing { .. }),
            waiting,
            failed: failed_outcome(record),
        }
    }
}

/// The scheduler's shared state; handlers and handles hold an `Arc` of it.
pub struct SchedulerInner {
    pub(crate) session: Session,
    pub(crate) catalogue: CatalogueHandle,
    pub(crate) now: Arc<dyn Fn() -> i64 + Send + Sync>,
    pub(crate) settings: Arc<dyn Fn() -> Settings + Send + Sync>,
    pub(crate) timers: Timers,
    pub(crate) on_wake: Option<Arc<dyn Fn(Wake) + Send + Sync>>,
    pub(crate) report: ReportFn,
    /// Settles run-control state in the commit that writes a scheduler-decided
    /// terminal outcome; absent leaves the scheduler state-only.
    pub(crate) settle_outcome: Option<SettleOutcomeFn>,
    /// Never commit, run a task, reconcile or ask for a wakeup.
    pub(crate) read_only: bool,
    /// The host telemetry handle; [`HarnessTelemetry::none`] when absent.
    pub(crate) telemetry: HarnessTelemetry,
    pub(crate) state: Mutex<Indexes>,
    /// Waiters by task id.
    pub(crate) task_waiters: Mutex<HashMap<TaskId, Vec<TaskWaiter>>>,
    /// Idle waiters by conversation (`None`: every ownerless root).
    pub(crate) idle_waiters: Mutex<Vec<IdleWaiter>>,
    /// Allocates the cancellation token of each registered waiter.
    pub(crate) waiter_tokens: AtomicU64,
    /// Coalesces wake scheduling.
    pub(crate) wake_scheduled: AtomicBool,
    /// Last wake delivered to `on_wake`.
    pub(crate) last_wake: Mutex<Option<Wake>>,
    /// The armed sleep timer, with its deadline so a later (stale) wake
    /// snapshot cannot replace an earlier one.
    pub(crate) timer: Mutex<Option<ArmedTimer>>,
    /// The first scheduler commit failure latch (see
    /// [`SchedulerInner::fail_scheduling`]).
    ///
    /// Set once, the first failure winning, and never cleared: the Session's own
    /// failure latch is what actually refuses further work, so this only keeps
    /// the failure *report* to one and stops the drain loop from retrying
    /// against a dead line.
    pub(crate) failed: AtomicBool,
}

impl std::fmt::Debug for SchedulerInner {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SchedulerInner").finish_non_exhaustive()
    }
}
