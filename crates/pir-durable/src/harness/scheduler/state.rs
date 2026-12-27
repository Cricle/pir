use super::*;

/// One reservation: the invocation created on the line, and what it runs.
#[derive(Clone)]
pub struct Reservation {
    /// The in-memory invocation.
    pub invocation: Arc<Invocation>,
    /// The definition resolved at reservation.
    pub task: Arc<dyn ErasedTask>,
    /// The catalogue snapshot taken at reservation.
    pub catalogue: TaskCatalogue,
}

// ─── State a task commits for itself ────────────────────────────────────────

/// What a runtime commit replaces the task's state with (upstream
/// `NextTaskState`). `pending` is never returned: only reconciliation and
/// handover write it.
#[derive(Clone, Debug, PartialEq)]
pub enum NextTaskState {
    /// Keep running from a (possibly new) checkpoint.
    Running {
        /// Complete durable state.
        checkpoint: Value,
    },
    /// Park until every task in `on` is terminal.
    Waiting {
        /// Complete durable state.
        checkpoint: Value,
        /// Tasks to wait for.
        on: Vec<TaskId>,
        /// How the wait treats failures.
        policy: JoinPolicy,
    },
    /// Park until the harness clock reaches `until`.
    Sleeping {
        /// Complete durable state.
        checkpoint: Value,
        /// Wake-up time in milliseconds on the harness clock.
        until: i64,
    },
    /// Decide the outcome.
    Terminal {
        /// The decided outcome.
        outcome: TaskOutcome,
    },
}

impl NextTaskState {
    /// The durable state this becomes.
    #[must_use]
    pub fn to_state(&self) -> TaskState {
        match self {
            Self::Running { checkpoint } => TaskState::Running {
                checkpoint: checkpoint.clone(),
            },
            Self::Waiting {
                checkpoint,
                on,
                policy,
            } => TaskState::Waiting {
                checkpoint: checkpoint.clone(),
                on: on.clone(),
                policy: *policy,
            },
            Self::Sleeping { checkpoint, until } => TaskState::Sleeping {
                checkpoint: checkpoint.clone(),
                until: *until,
            },
            Self::Terminal { outcome } => TaskState::Terminal {
                outcome: outcome.clone(),
            },
        }
    }

    /// The phase name of a checkpoint-bearing state.
    #[must_use]
    pub fn phase(&self) -> Option<&str> {
        let checkpoint = match self {
            Self::Running { checkpoint }
            | Self::Waiting { checkpoint, .. }
            | Self::Sleeping { checkpoint, .. } => checkpoint,
            Self::Terminal { .. } => return None,
        };
        checkpoint.get("phase").and_then(Value::as_str)
    }
}

// ─── Wake and inspection ────────────────────────────────────────────────────

/// When the scheduler next needs a running process (spec §5.6).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Wake {
    /// Some task can run now or is running, or a reconcile pass has work left.
    pub active: bool,
    /// The earliest sleep not yet due.
    pub at: Option<i64>,
}

/// Why a task cannot be reserved (upstream `BlockedReason`).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum BlockedReason {
    /// No registered definition has the task's name.
    MissingTask,
    /// The stored version is newer than the definition's.
    TaskTooOld,
    /// The stored version is older and the migration failed.
    MigrationFailed,
    /// `restarts` reached `settings.restartLimit`.
    RestartLimit,
}

impl BlockedReason {
    /// The persisted `reason` string of an orphaned outcome.
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            Self::MissingTask => "missing_task",
            Self::TaskTooOld => "task_too_old",
            Self::MigrationFailed => "migration_failed",
            Self::RestartLimit => "restart_limit",
        }
    }
}

/// Whether scheduling is running, paused, or closing.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SchedulingState {
    /// `resume()` was called and close has not begun.
    Running,
    /// Opened and inspecting, but not scheduling.
    Paused,
    /// Close began.
    Closing,
}

/// What the scheduler would do with one live task (upstream `TaskInspection`).
#[derive(Clone, Debug, PartialEq)]
pub enum TaskInspectionState {
    /// An invocation is active.
    Running,
    /// The next pass reserves it; `migrates` when a migration will run.
    Ready {
        /// Whether the definition is newer and has a migration.
        migrates: bool,
    },
    /// Waits for these live tasks.
    Waiting {
        /// Live tasks it waits for.
        on: Vec<TaskId>,
    },
    /// Sleeps until the harness clock reaches `until`.
    Sleeping {
        /// The deadline.
        until: i64,
    },
    /// Outcome decided; waits for owned work.
    Completing,
    /// Cannot be reserved.
    Blocked {
        /// Why.
        reason: BlockedReason,
    },
}

/// One live task and what the scheduler would do with it.
#[derive(Clone, Debug, PartialEq)]
pub struct TaskInspection {
    /// The committed record.
    pub record: TaskRecord,
    /// The derived state.
    pub state: TaskInspectionState,
}

/// Scheduling state and every live task.
#[derive(Clone, Debug)]
pub struct Inspection {
    /// Whether scheduling runs.
    pub scheduling: SchedulingState,
    /// Every live task, in id order.
    pub tasks: Vec<TaskInspection>,
    /// Whether a reconcile pass still has work.
    pub reconciling: bool,
}

/// The outcome of [`TaskScheduler::abort`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AbortResult {
    /// The mark is durable (or the task already settled).
    Marked,
    /// The task was already terminal.
    Terminal,
}

// ─── Scheduler options ──────────────────────────────────────────────────────

/// A report sink: `(message, info)`.
pub type ReportFn = Arc<dyn Fn(&str, ReportInfo) + Send + Sync>;

/// The hook that settles run-control state when the scheduler itself decides
/// a terminal outcome (upstream `settleOutcome`).
///
/// It runs inside the same commit as the terminal task write, so a
/// `faulted`/`aborted`/`orphaned` task and the run it owned cannot diverge:
/// the generation lane uses it to end `pi.live.run` and settle the queued
/// inputs. Receives the open [`Transaction`], the terminal [`TaskRecord`], the
/// decided [`TaskOutcome`], and the scheduler's [`CatalogueHandle`] (for
/// `after_failed_run`'s successor run).
pub type SettleOutcomeFn = Arc<
    dyn for<'a> Fn(
            &'a mut Transaction,
            &'a TaskRecord,
            &'a TaskOutcome,
            &'a CatalogueHandle,
        ) -> pir_ai_types::BoxFuture<'a, Result<(), StorageError>>
        + Send
        + Sync,
>;

/// Options for opening a scheduler.
#[derive(Clone, Default)]
pub struct TaskSchedulerOptions {
    /// The harness clock in epoch milliseconds. Every process that opens the
    /// same storage must use the same clock (sleeps store deadlines on it).
    pub now: Option<Arc<dyn Fn() -> i64 + Send + Sync>>,
    /// Resolved settings, read at each use.
    pub settings: Option<Arc<dyn Fn() -> Settings + Send + Sync>>,
    /// Host timers. Defaults to the native timer.
    pub timers: Option<Timers>,
    /// Replaces the built-in sleep timer: called with the new [`Wake`].
    pub on_wake: Option<Arc<dyn Fn(Wake) + Send + Sync>>,
    /// Receives failures that do not fail the calling operation.
    pub report: Option<ReportFn>,
    /// Settles run-control state for a scheduler-decided outcome (see
    /// [`SettleOutcomeFn`]). A failing hook is reported and never blocks the
    /// terminal task write.
    pub settle_outcome: Option<SettleOutcomeFn>,
    /// Open as a viewer: load live tasks as committed, run nothing, commit
    /// nothing, and never ask for a wakeup (upstream
    /// `TaskSchedulerOptions.readOnly`). [`SessionOptions::read_only`] is
    /// normally set from the same flag; either one enables the behavior.
    pub read_only: bool,
    /// Options for the session the scheduler opens over the storage. Its
    /// `telemetry` handle is also the scheduler's emission handle.
    pub session: Option<SessionOptions>,
}

impl std::fmt::Debug for TaskSchedulerOptions {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("TaskSchedulerOptions")
            .field("on_wake", &self.on_wake.is_some())
            .field("report", &self.report.is_some())
            .field("settle_outcome", &self.settle_outcome.is_some())
            .finish_non_exhaustive()
    }
}
