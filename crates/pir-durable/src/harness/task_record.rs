//! The durable task record: one objective, ordered phases, one task-wide
//! budget, and declared checks — expressed as a durable task the existing
//! `TaskScheduler` runs (0.3.4 milestone B1).
//!
//! # Why this lives here and not in the engine
//!
//! `pir-durable` must stay independent: `tests/version_consistency.rs`'s
//! `extracted_crates_never_depend_on_the_engine` gate fails any extracted crate
//! that reaches for `pir-core`. So this module describes *what* a task is and
//! leaves *how a phase talks to the agent* to a host-supplied
//! [`PhaseRunner`] — the same shape `HarnessOptions` already uses for
//! `registry`, `settings`, `timers` and `now`.
//!
//! The chosen lane is deliberately **not** a field. `Lane` is the mode
//! plugin's vocabulary; storing it here would force a dependency edge that does
//! not exist in either direction. The neutral parts (phases, budget, checks,
//! attempts, status) live in the checkpoint, and a host that knows what a lane
//! is writes its name into the checkpoint's `lane` slot as data.
//!
//! # What B1 owns, and what it does not
//!
//! B1 is the record and its durability: open a task, record that phases ran,
//! reopen from storage, still see them. The engine call itself — one
//! `agent_loop` per phase — is B2's seam, and B2's go/no-go already proved it
//! is a caller-side budget subtraction over `LoopDeps`/`LoopResult`
//! (`tests/task_budget_spans_phases.rs`). This module therefore defines the
//! checkpoint both halves share and the arithmetic that must not drift
//! between them.

use serde_json::{json, Value};

use crate::context::Context;
use crate::harness::scheduler::runtime::TaskRuntime;
use crate::harness::scheduler::NextTaskState;
use crate::harness::task::{define_task, phase_handler, PhaseHandler, RunningTask, Task};
use crate::ids::TaskId;
use crate::types::{TaskOutcome, TaskRecord, TaskState};

/// The task kind every record of this shape registers under.
pub const TASK_RECORD_KIND: &str = "pir.task";

/// Bumped when the checkpoint shape changes; [`TaskCheckpoint::from_value`]
/// refuses a newer version rather than silently mis-reading it.
pub const TASK_RECORD_VERSION: i64 = 1;

// ─── the specification ──────────────────────────────────────────────────────

/// What a task is trying to achieve, independent of any one phase.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TaskSpec {
    /// The task's one-line objective. Carried into the checkpoint so a resumed
    /// task still knows what it was for.
    pub objective: String,
    /// Ordered phases; each runs one or more agent turns.
    pub phases: Vec<TaskPhase>,
    /// The budget the **whole** task draws from, not each phase.
    pub budget: TaskBudget,
    /// Checks that must exit 0 before the task may report success.
    pub checks: Vec<CheckSpec>,
}

impl TaskSpec {
    /// A specification with an objective and ordered phase instructions.
    ///
    /// `budget` starts at [`TaskBudget::default`]; callers that know their
    /// limits set it explicitly. Checks are empty until a caller declares
    /// them, which keeps a bare task runnable.
    pub fn new(objective: impl Into<String>, phases: Vec<TaskPhase>) -> Self {
        Self {
            objective: objective.into(),
            phases,
            budget: TaskBudget::default(),
            checks: Vec::new(),
        }
    }

    /// Attach the task-wide budget.
    #[must_use]
    pub fn with_budget(mut self, budget: TaskBudget) -> Self {
        self.budget = budget;
        self
    }

    /// Declare the checks that gate success.
    #[must_use]
    pub fn with_checks(mut self, checks: Vec<CheckSpec>) -> Self {
        self.checks = checks;
        self
    }

    /// Refuse a specification the scheduler could not run.
    ///
    /// A task with no phases cannot advance, and an empty phase name cannot be
    /// dispatched — both are authoring mistakes worth failing loudly at build
    /// time rather than as a scheduler fault an hour later.
    pub fn validate(&self) -> Result<(), TaskSpecError> {
        if self.phases.is_empty() {
            return Err(TaskSpecError::NoPhases);
        }
        if let Some(phase) = self
            .phases
            .iter()
            .find(|phase| phase.name.trim().is_empty())
        {
            return Err(TaskSpecError::EmptyPhaseName {
                instruction: phase.instruction.clone(),
            });
        }
        if let Some(phase) = self
            .phases
            .iter()
            .find(|phase| phase.instruction.trim().is_empty())
        {
            return Err(TaskSpecError::EmptyPhaseInstruction {
                name: phase.name.clone(),
            });
        }
        let mut names = std::collections::BTreeSet::new();
        if let Some(phase) = self
            .phases
            .iter()
            .find(|phase| !names.insert(phase.name.as_str()))
        {
            return Err(TaskSpecError::DuplicatePhaseName {
                name: phase.name.clone(),
            });
        }
        if let Some(check) = self
            .checks
            .iter()
            .find(|check| check.command.trim().is_empty())
        {
            return Err(TaskSpecError::EmptyCheckCommand {
                cwd: check.cwd.clone(),
            });
        }
        if self.budget.max_turns == 0 {
            return Err(TaskSpecError::ZeroTurnBudget);
        }
        if self.phases.len() > TASK_RECORD_MAX_PHASES {
            return Err(TaskSpecError::TooManyPhases {
                count: self.phases.len(),
            });
        }
        if self.checks.len() > TASK_RECORD_MAX_CHECKS {
            return Err(TaskSpecError::TooManyChecks {
                count: self.checks.len(),
            });
        }
        Ok(())
    }
}

/// A cap on declared phases.
///
/// The checkpoint carries the phase list as JSON inside a single durable
/// record, so an unbounded list would let one task bloat every commit that
/// touches it. 64 is far above any real plan and far below a problem.
pub const TASK_RECORD_MAX_PHASES: usize = 64;

/// A cap on declared checks, for the reason [`TASK_RECORD_MAX_PHASES`] gives:
/// the whole check list is serialized into the same durable checkpoint on every
/// commit. Checks run sequentially and fail-fast, so a real task declares a
/// handful; 64 matches the phase cap and bounds the record either way.
pub const TASK_RECORD_MAX_CHECKS: usize = 64;

/// One phase: a name the scheduler dispatches on, and the instruction the
/// host hands the agent loop.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TaskPhase {
    /// Scheduler-visible phase name. Must be non-empty and unique.
    pub name: String,
    /// The instruction this phase hands the agent loop.
    pub instruction: String,
}

impl TaskPhase {
    /// A named phase with its instruction.
    pub fn new(name: impl Into<String>, instruction: impl Into<String>) -> Self {
        Self {
            name: name.into(),
            instruction: instruction.into(),
        }
    }
}

/// The budget the whole task draws from.
///
/// Both halves are enforced by the task record, not by the engine: B2's
/// go/no-go showed the loop reads `max_total_tokens` **between turns**, so a
/// single-turn phase can overspend without the loop noticing. The record
/// therefore debits first and refuses the next phase itself.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct TaskBudget {
    /// Turns across ALL phases.
    pub max_turns: u64,
    /// Tokens summed across ALL phases.
    pub max_tokens: u64,
}

impl Default for TaskBudget {
    /// Unlimited, matching `LoopDeps`' own defaults (`usize::MAX` turns, 0 =
    /// no token cap), so a task without an explicit budget behaves like a
    /// plain agent run.
    fn default() -> Self {
        Self {
            max_turns: u64::MAX,
            max_tokens: 0,
        }
    }
}

impl TaskBudget {
    /// Whether the token cap is armed (0 means unlimited, like `LoopDeps`).
    #[must_use]
    pub fn has_token_cap(&self) -> bool {
        self.max_tokens > 0
    }

    /// Whether the turn budget is exhausted.
    ///
    /// A zero token value is ambiguous here: it means either no token cap or a
    /// fully spent cap. [`TaskCheckpoint::budget_is_exhausted`] combines the
    /// remaining amount with the declared cap stored in the checkpoint.
    #[must_use]
    pub fn is_exhausted(&self) -> bool {
        self.max_turns == 0
    }

    /// Subtract one phase's spend.
    ///
    /// This is the whole of the task-wide arithmetic, and it lives here rather
    /// than in the host so the engine side and the record cannot drift apart on
    /// it. Saturating: an overspent phase leaves zero, never a wrapped huge
    /// number that would read as "plenty left".
    #[must_use]
    pub fn debit(self, spent: PhaseSpend) -> Self {
        Self {
            max_turns: self.max_turns.saturating_sub(spent.turns),
            max_tokens: if self.has_token_cap() {
                self.max_tokens.saturating_sub(spent.tokens)
            } else {
                0
            },
        }
    }
}

/// What one phase cost.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct PhaseSpend {
    /// Turns the phase actually ran.
    pub turns: u64,
    /// Tokens the phase actually spent.
    pub tokens: u64,
}

/// One declared verification command.
///
/// Matched **verbatim**, like the plan contract: not a regex, not a
/// description. The model has to run exactly this string.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CheckSpec {
    /// The exact command string an agent must run.
    pub command: String,
    /// Working directory the command must run in.
    pub cwd: String,
}

impl CheckSpec {
    /// A check command and the directory it runs in.
    pub fn new(command: impl Into<String>, cwd: impl Into<String>) -> Self {
        Self {
            command: command.into(),
            cwd: cwd.into(),
        }
    }
}

/// Why a specification cannot be built into a durable task.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum TaskSpecError {
    /// A task with no phases can never advance.
    NoPhases,
    /// A phase name is blank, so the scheduler could not dispatch it.
    EmptyPhaseName {
        /// The offending phase's instruction, for the error message.
        instruction: String,
    },
    /// A phase instruction is blank.
    EmptyPhaseInstruction {
        /// The phase name whose instruction was empty.
        name: String,
    },
    /// A declared check command is blank and would otherwise trivially succeed.
    EmptyCheckCommand {
        /// The check's working directory, for diagnostics.
        cwd: String,
    },
    /// Explicit zero turns cannot execute a phase; use `u64::MAX` for unlimited.
    ZeroTurnBudget,
    /// A phase name occurs more than once, so the ledger cannot distinguish it.
    DuplicatePhaseName {
        /// The duplicated scheduler-visible name.
        name: String,
    },
    /// More phases than [`TASK_RECORD_MAX_PHASES`].
    TooManyPhases {
        /// How many were declared.
        count: usize,
    },
    /// More checks than [`TASK_RECORD_MAX_CHECKS`].
    TooManyChecks {
        /// How many were declared.
        count: usize,
    },
}

impl std::fmt::Display for TaskSpecError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::NoPhases => write!(f, "a task must declare at least one phase"),
            Self::EmptyPhaseName { instruction } => write!(
                f,
                "a task phase needs a non-empty name (instruction: {instruction:?})"
            ),
            Self::EmptyPhaseInstruction { name } => {
                write!(f, "task phase {name:?} needs a non-empty instruction")
            }
            Self::EmptyCheckCommand { cwd } => {
                write!(f, "a declared check command cannot be empty (cwd {cwd:?})")
            }
            Self::ZeroTurnBudget => write!(f, "a task turn budget must be positive"),
            Self::DuplicatePhaseName { name } => {
                write!(f, "a task repeats phase name {name:?}")
            }
            Self::TooManyPhases { count } => write!(
                f,
                "a task declares {count} phases; the limit is {TASK_RECORD_MAX_PHASES}"
            ),
            Self::TooManyChecks { count } => write!(
                f,
                "a task declares {count} checks; the limit is {TASK_RECORD_MAX_CHECKS}"
            ),
        }
    }
}

impl std::error::Error for TaskSpecError {}

// ─── the checkpoint ─────────────────────────────────────────────────────────

/// One phase's committed result.
///
/// The attempt ledger is the point: D2b's "this task already failed once" and
/// D4's escalation both read it, so a phase result is never just a status.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PhaseRecord {
    /// The phase name this result belongs to.
    pub phase: String,
    /// How this phase ended.
    pub status: PhaseStatus,
    /// Turns the phase ran.
    pub turns: u64,
    /// Tokens the phase spent.
    pub tokens: u64,
}

/// How a phase ended.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PhaseStatus {
    /// The phase's instruction was carried out.
    Ran,
    /// The phase ran but its declared check did not pass.
    CheckFailed,
    /// The phase could not run because the budget was gone.
    BudgetExhausted,
    /// The phase's engine call failed.
    Failed,
    /// The operator (or its host) cancelled the phase before it finished.
    ///
    /// Deliberately distinct from [`PhaseStatus::Failed`]: a cancellation is
    /// neither a task fault nor a provider failure, and the phase it interrupted
    /// is still owed. A cancelled attempt does not satisfy its phase, so the
    /// checkpoint stays [`TaskStatus::Running`] and the task can be resumed.
    Cancelled,
}

impl PhaseStatus {
    /// The stable wire spelling stored in the checkpoint.
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Ran => "ran",
            Self::CheckFailed => "check_failed",
            Self::BudgetExhausted => "budget_exhausted",
            Self::Failed => "failed",
            Self::Cancelled => "cancelled",
        }
    }

    /// Read a wire spelling back.
    #[must_use]
    pub fn from_wire(value: &str) -> Option<Self> {
        Some(match value {
            "ran" => Self::Ran,
            "check_failed" => Self::CheckFailed,
            "budget_exhausted" => Self::BudgetExhausted,
            "failed" => Self::Failed,
            "cancelled" => Self::Cancelled,
            _ => return None,
        })
    }
}

/// Whether the whole task finished, and how.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TaskStatus {
    /// Phases remain.
    Running,
    /// Every phase ran and every declared check passed.
    Verified,
    /// The task finished but a check did not pass.
    Unverified,
    /// The budget ran out before the phases did.
    OutOfBudget,
    /// A phase's engine call failed.
    Failed,
}

impl TaskStatus {
    /// The stable wire spelling stored in the checkpoint.
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Running => "running",
            Self::Verified => "verified",
            Self::Unverified => "unverified",
            Self::OutOfBudget => "out_of_budget",
            Self::Failed => "failed",
        }
    }

    /// Read a wire spelling back.
    #[must_use]
    pub fn from_wire(value: &str) -> Option<Self> {
        Some(match value {
            "running" => Self::Running,
            "verified" => Self::Verified,
            "unverified" => Self::Unverified,
            "out_of_budget" => Self::OutOfBudget,
            "failed" => Self::Failed,
            _ => return None,
        })
    }

    /// Whether the task has stopped advancing.
    #[must_use]
    pub fn is_terminal(self) -> bool {
        !matches!(self, Self::Running)
    }
}

/// The durable state a task record carries, serialized as the scheduler
/// checkpoint.
///
/// This is the whole record's mutable half: objective, remaining budget, the
/// attempt ledger, the lane name (as data), and the status. `input` keeps the
/// declared [`TaskSpec`] (including the original budget) so a resumed task can
/// still dispatch a phase it has not reached.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TaskCheckpoint {
    /// The shape version this checkpoint was written at.
    pub version: i64,
    /// The task's objective, copied from the spec.
    pub objective: String,
    /// The declared phases, checks, and initial budget, so a resume can
    /// dispatch its remaining work and retain the cap sentinels.
    pub spec: Value,
    /// What is LEFT of the task budget — never the original total. A restart
    /// that restored the total would hand back budget already spent (B2).
    pub budget: TaskBudget,
    /// Phase results in completion order.
    pub attempts: Vec<PhaseRecord>,
    /// The lane name a host chose, as data.
    pub lane: Option<String>,
    /// Why that lane was chosen, as data.
    pub lane_reason: Option<String>,
    /// Where the task stands.
    pub status: TaskStatus,
}

impl TaskCheckpoint {
    /// The first checkpoint of a validated spec: the first phase is current and
    /// nothing has been spent.
    #[must_use]
    pub fn start(spec: &TaskSpec) -> Self {
        Self {
            version: TASK_RECORD_VERSION,
            objective: spec.objective.clone(),
            spec: json!({
                "phases": spec
                    .phases
                    .iter()
                    .map(|phase| json!({ "name": phase.name, "instruction": phase.instruction }))
                    .collect::<Vec<_>>(),
                "checks": spec
                    .checks
                    .iter()
                    .map(|check| json!({ "command": check.command, "cwd": check.cwd }))
                    .collect::<Vec<_>>(),
                "initialBudget": {
                    "maxTurns": spec.budget.max_turns,
                    "maxTokens": spec.budget.max_tokens,
                },
            }),
            budget: spec.budget,
            attempts: Vec::new(),
            lane: None,
            lane_reason: None,
            status: TaskStatus::Running,
        }
    }

    /// The phase the scheduler should dispatch, or `None` when every declared
    /// phase has a result.
    #[must_use]
    pub fn current_phase(&self) -> Option<TaskPhase> {
        // Only a completed attempt settles its phase. A cancelled attempt
        // leaves the phase owed, so a cancel followed by a resume re-dispatches
        // exactly the phase that was interrupted instead of skipping it.
        let done: std::collections::BTreeSet<&str> = self
            .attempts
            .iter()
            .filter(|attempt| attempt.status != PhaseStatus::Cancelled)
            .map(|attempt| attempt.phase.as_str())
            .collect();
        self.phases()
            .into_iter()
            .find(|phase| !done.contains(phase.name.as_str()))
    }

    /// Every declared phase, read back from the spec.
    ///
    /// Lenient on purpose: this is the reading shape callers iterate, and a
    /// checkpoint that reached here has already passed
    /// [`TaskCheckpoint::from_value`]'s strict validation. Reading a malformed
    /// entry silently as "absent" is this method's old bug; the refusal now
    /// happens at the only place a checkpoint is *admitted*, and
    /// [`TaskCheckpoint::try_phases`] exposes the strict form for callers that
    /// hold a `spec` value directly.
    #[must_use]
    pub fn phases(&self) -> Vec<TaskPhase> {
        Self::phases_from(&self.spec).unwrap_or_default()
    }

    /// Every declared check, read back from the spec (see [`Self::phases`]).
    #[must_use]
    pub fn checks(&self) -> Vec<CheckSpec> {
        Self::checks_from(&self.spec).unwrap_or_default()
    }

    /// Strictly read the phases out of a spec value.
    ///
    /// Unlike [`Self::phases`], every malformation is an error rather than an
    /// empty or truncated list: an absent `phases`, a non-array, an empty array,
    /// or an entry missing `name`/`instruction` (or carrying the wrong type) is
    /// refused. An empty phase list is the dangerous case — a task with no
    /// phases has no work to do and would otherwise settle `verified`.
    pub fn try_phases(spec: &Value) -> Result<Vec<TaskPhase>, TaskCheckpointError> {
        Self::phases_from(spec)
    }

    /// Strictly read the checks out of a spec value.
    ///
    /// For this one the half-applied shape is what matters: a check the model
    /// cannot read is a check nobody runs, so an entry missing `command`/`cwd`
    /// is refused instead of being dropped.
    pub fn try_checks(spec: &Value) -> Result<Vec<CheckSpec>, TaskCheckpointError> {
        Self::checks_from(spec)
    }

    fn phases_from(spec: &Value) -> Result<Vec<TaskPhase>, TaskCheckpointError> {
        let phases = spec
            .get("phases")
            .ok_or(TaskCheckpointError::MissingField {
                field: "spec.phases",
            })?
            .as_array()
            .ok_or(TaskCheckpointError::MalformedField {
                field: "spec.phases",
            })?;
        if phases.is_empty() {
            return Err(TaskCheckpointError::EmptyPhases);
        }
        let mut out = Vec::with_capacity(phases.len());
        let mut names = std::collections::BTreeSet::new();
        for phase in phases {
            let name = phase
                .get("name")
                .and_then(Value::as_str)
                .ok_or(TaskCheckpointError::MalformedField {
                    field: "spec.phases[].name",
                })?
                .to_owned();
            if !names.insert(name.clone()) {
                return Err(TaskCheckpointError::DuplicatePhase { name });
            }
            let instruction = phase
                .get("instruction")
                .and_then(Value::as_str)
                .ok_or(TaskCheckpointError::MalformedField {
                    field: "spec.phases[].instruction",
                })?
                .to_owned();
            out.push(TaskPhase { name, instruction });
        }
        Ok(out)
    }

    fn checks_from(spec: &Value) -> Result<Vec<CheckSpec>, TaskCheckpointError> {
        // Checks are optional by construction (`TaskSpec::new` starts empty),
        // so an absent slot still means "none declared"; a present slot must be
        // a well-formed array of strings, however.
        let Some(checks) = spec.get("checks") else {
            return Ok(Vec::new());
        };
        let checks = checks
            .as_array()
            .ok_or(TaskCheckpointError::MalformedField {
                field: "spec.checks",
            })?;
        let mut out = Vec::with_capacity(checks.len());
        for check in checks {
            let command = check
                .get("command")
                .and_then(Value::as_str)
                .ok_or(TaskCheckpointError::MalformedField {
                    field: "spec.checks[].command",
                })?
                .to_owned();
            let cwd = check
                .get("cwd")
                .and_then(Value::as_str)
                .ok_or(TaskCheckpointError::MalformedField {
                    field: "spec.checks[].cwd",
                })?
                .to_owned();
            out.push(CheckSpec { command, cwd });
        }
        Ok(out)
    }

    /// Whether the remaining task budget is exhausted, using the original
    /// token cap because zero remaining tokens is otherwise indistinguishable
    /// from an uncapped task.
    #[must_use]
    pub fn budget_is_exhausted(&self) -> bool {
        self.budget_is_exhausted_with(self.budget)
    }

    fn initial_budget(&self) -> TaskBudget {
        let Some(budget) = self.spec.get("initialBudget") else {
            // Legacy v1 checkpoints did not retain the original cap. The turn
            // debit was reversible while a task was running: remaining turns
            // plus recorded turns recovers the uncapped `u64::MAX` sentinel.
            let spent = self.attempts.iter().fold(
                TaskBudget {
                    max_turns: 0,
                    max_tokens: 0,
                },
                |spent, attempt| TaskBudget {
                    max_turns: spent.max_turns.saturating_add(attempt.turns),
                    max_tokens: spent.max_tokens.saturating_add(attempt.tokens),
                },
            );
            return TaskBudget {
                max_turns: self.budget.max_turns.saturating_add(spent.max_turns),
                max_tokens: if self.budget.has_token_cap() {
                    self.budget.max_tokens.saturating_add(spent.max_tokens)
                } else {
                    0
                },
            };
        };
        TaskBudget {
            max_turns: budget
                .get("maxTurns")
                .and_then(Value::as_u64)
                .unwrap_or(self.budget.max_turns),
            max_tokens: budget
                .get("maxTokens")
                .and_then(Value::as_u64)
                .unwrap_or(self.budget.max_tokens),
        }
    }

    fn budget_is_exhausted_with(&self, remaining: TaskBudget) -> bool {
        remaining.max_turns == 0
            || (self.initial_budget().has_token_cap() && remaining.max_tokens == 0)
    }

    /// Record one phase result and debit the budget by what it spent.
    ///
    /// The debit happens here, in one place, so the host cannot forget it —
    /// which is the failure B2's test was written to catch.
    ///
    /// If the debit exhausts the budget while phases remain, the **next**
    /// unrun phase is recorded as [`PhaseStatus::BudgetExhausted`] in the same
    /// step. That entry is the evidence D4 needs ("the lane ran out of budget
    /// here"), and leaving it out would make an exhausted task look like one
    /// that simply stopped.
    #[must_use]
    pub fn record_phase(&self, record: PhaseRecord) -> Self {
        let spent = PhaseSpend {
            turns: record.turns,
            tokens: record.tokens,
        };
        let mut next = self.clone();
        let initial_budget = self.initial_budget();
        next.budget = self.budget.debit(spent);
        if initial_budget.max_turns == u64::MAX {
            // Preserve the no-cap sentinel so every phase continues to use the
            // host's configured per-phase default rather than a huge leftover.
            next.budget.max_turns = u64::MAX;
        }
        next.status = status_after(self, &record, next.budget);
        let record_was_budget_marker = record.status == PhaseStatus::BudgetExhausted;
        next.attempts.push(record);
        if next.status == TaskStatus::OutOfBudget && !record_was_budget_marker {
            if let Some(blocked) = next.current_phase() {
                next.attempts.push(PhaseRecord {
                    phase: blocked.name,
                    status: PhaseStatus::BudgetExhausted,
                    turns: 0,
                    tokens: 0,
                });
            }
        }
        next
    }

    /// The status this checkpoint would settle to once its phases and checks
    /// are accounted for.
    ///
    /// A record with no declared phases never settles `verified`: "no work to
    /// do" is not "work verified". That state is unreachable through
    /// [`TaskCheckpoint::from_value`] (which refuses [`TaskCheckpointError::EmptyPhases`]),
    /// but the guard keeps a directly built checkpoint from claiming success.
    ///
    /// A record that recorded [`TaskStatus::OutOfBudget`] reserved one more
    /// attempt: the next phase is dispatched so it can be refused as a budget
    /// marker, and the record's own status decides here. [`Self::record_phase`]
    /// then re-commits the marker and applies [`Self::budget_settle`].
    #[must_use]
    pub fn settle(&self) -> TaskStatus {
        if self.status.is_terminal() {
            return self.status;
        }
        if self.phases().is_empty() {
            return TaskStatus::Failed;
        }
        if self.current_phase().is_some() {
            return TaskStatus::Running;
        }
        // Every declared phase has a result. A spent task budget is the
        // strongest final verdict: the old rule trusted the stored status,
        // which a resumed task could not rely on without dispatching a phase
        // just to hear the refusal.
        self.budget_settle()
    }

    /// The status a fully recorded checkpoint settles to: `OutOfBudget` when the
    /// task budget is spent and phases were refused, otherwise `Verified`.
    fn budget_settle(&self) -> TaskStatus {
        if self.budget_is_exhausted() {
            TaskStatus::OutOfBudget
        } else {
            TaskStatus::Verified
        }
    }

    /// The same checkpoint with `status`, for a terminal commit that must still
    /// be a complete checkpoint.
    ///
    /// A settled record is committed as its full [`TaskCheckpoint::to_value`],
    /// never a bare `{"status": ...}` receipt: a reader (and
    /// [`TaskRecordView::read`] in particular) reads the same shape from a
    /// settled task as from a live one, so the ledger is not stranded behind a
    /// second format.
    #[must_use]
    pub fn with_status(&self, status: TaskStatus) -> Self {
        let mut next = self.clone();
        next.status = status;
        next
    }

    /// Serialize for the scheduler checkpoint slot.
    ///
    /// `phase` is not decoration: the scheduler dispatches by the checkpoint's
    /// `phase` field (`TaskDefinition::phase_for`), so a checkpoint without it
    /// faults immediately with "no handler for phase". It therefore holds
    /// [`DISPATCH_PHASE`] — the one registered handler — while the **real**
    /// phase to run is derived from the spec plus the attempt ledger by
    /// [`TaskCheckpoint::current_phase`]. That is what keeps the definition a
    /// constant instead of one rebuilt per task.
    #[must_use]
    pub fn to_value(&self) -> Value {
        json!({
            "version": self.version,
            "phase": DISPATCH_PHASE,
            "objective": self.objective,
            "spec": self.spec,
            "budget": {
                "maxTurns": self.budget.max_turns,
                "maxTokens": self.budget.max_tokens,
            },
            "attempts": self
                .attempts
                .iter()
                .map(|attempt| json!({
                    "phase": attempt.phase,
                    "status": attempt.status.as_str(),
                    "turns": attempt.turns,
                    "tokens": attempt.tokens,
                }))
                .collect::<Vec<_>>(),
            "lane": self.lane,
            "laneReason": self.lane_reason,
            "status": self.status.as_str(),
        })
    }

    /// Read a checkpoint written by [`TaskCheckpoint::to_value`].
    ///
    /// Refuses a version newer than this build understands instead of
    /// mis-reading it: a silent downgrade of a task's state is worse than a
    /// fault.
    pub fn from_value(value: &Value) -> Result<Self, TaskCheckpointError> {
        let version = value
            .get("version")
            .and_then(Value::as_i64)
            .ok_or(TaskCheckpointError::MissingField { field: "version" })?;
        if version > TASK_RECORD_VERSION {
            return Err(TaskCheckpointError::UnsupportedVersion {
                found: version,
                supported: TASK_RECORD_VERSION,
            });
        }
        let objective = value
            .get("objective")
            .and_then(Value::as_str)
            .ok_or(TaskCheckpointError::MissingField { field: "objective" })?
            .to_owned();
        let spec = value
            .get("spec")
            .cloned()
            .ok_or(TaskCheckpointError::MissingField { field: "spec" })?;
        // Validate the spec here, at the one place a checkpoint is admitted, so
        // no downstream reader ever has to guess whether a missing phase is
        // "empty" or "corrupt". Without this an empty/malformed `spec.phases`
        // made `current_phase()` return `None`, and `settle()` read that as
        // "every phase done" -> a task that never ran settling `verified`.
        let _ = Self::phases_from(&spec)?;
        let _ = Self::checks_from(&spec)?;
        let budget = value
            .get("budget")
            .ok_or(TaskCheckpointError::MissingField { field: "budget" })?;
        let budget = TaskBudget {
            max_turns: budget.get("maxTurns").and_then(Value::as_u64).ok_or(
                TaskCheckpointError::MissingField {
                    field: "budget.maxTurns",
                },
            )?,
            max_tokens: budget.get("maxTokens").and_then(Value::as_u64).ok_or(
                TaskCheckpointError::MissingField {
                    field: "budget.maxTokens",
                },
            )?,
        };
        let mut attempts = Vec::new();
        if let Some(entries) = value.get("attempts").and_then(Value::as_array) {
            for entry in entries {
                let phase = entry
                    .get("phase")
                    .and_then(Value::as_str)
                    .ok_or(TaskCheckpointError::MissingField {
                        field: "attempts.phase",
                    })?
                    .to_owned();
                let status_text = entry.get("status").and_then(Value::as_str).ok_or(
                    TaskCheckpointError::MissingField {
                        field: "attempts.status",
                    },
                )?;
                let status = PhaseStatus::from_wire(status_text).ok_or(
                    TaskCheckpointError::UnknownStatus {
                        status: status_text.to_owned(),
                    },
                )?;
                attempts.push(PhaseRecord {
                    phase,
                    status,
                    turns: entry.get("turns").and_then(Value::as_u64).unwrap_or(0),
                    tokens: entry.get("tokens").and_then(Value::as_u64).unwrap_or(0),
                });
            }
        }
        let status_text = value
            .get("status")
            .and_then(Value::as_str)
            .ok_or(TaskCheckpointError::MissingField { field: "status" })?;
        let status =
            TaskStatus::from_wire(status_text).ok_or(TaskCheckpointError::UnknownStatus {
                status: status_text.to_owned(),
            })?;
        Ok(Self {
            version,
            objective,
            spec,
            budget,
            attempts,
            lane: value.get("lane").and_then(Value::as_str).map(str::to_owned),
            lane_reason: value
                .get("laneReason")
                .and_then(Value::as_str)
                .map(str::to_owned),
            status,
        })
    }
}

/// The status a checkpoint takes on after recording one phase.
///
/// Extracted so the rule is testable on its own and reads the same way forever:
/// a failed or check-failed phase is the *strongest* verdict and wins; an
/// exhausted budget is next; a fully recorded task is verified.
fn status_after(
    before: &TaskCheckpoint,
    record: &PhaseRecord,
    after_budget: TaskBudget,
) -> TaskStatus {
    match record.status {
        PhaseStatus::Failed => TaskStatus::Failed,
        PhaseStatus::CheckFailed => TaskStatus::Unverified,
        PhaseStatus::BudgetExhausted => TaskStatus::OutOfBudget,
        // A cancellation is not a verdict on the work: the phase is still
        // owed, so the task stays in flight and can be resumed. Recording it
        // as `Failed` (the old path) made a user's stop look like a provider
        // fault and blocked the resume that is the whole point of stopping.
        PhaseStatus::Cancelled => TaskStatus::Running,
        PhaseStatus::Ran => {
            let done = before
                .attempts
                .iter()
                .chain(std::iter::once(record))
                .filter(|attempt| attempt.status == PhaseStatus::Ran)
                .count();
            if done >= before.phases().len() {
                TaskStatus::Verified
            } else if before.budget_is_exhausted_with(after_budget) {
                // Ran, phases remain, and nothing is left to spend.
                TaskStatus::OutOfBudget
            } else {
                TaskStatus::Running
            }
        }
    }
}

/// Why a checkpoint could not be read.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum TaskCheckpointError {
    /// A required field was absent.
    MissingField {
        /// The field's JSON path.
        field: &'static str,
    },
    /// A status string this build does not know.
    UnknownStatus {
        /// The unrecognized spelling.
        status: String,
    },
    /// A field was present but had the wrong shape (not an array, not a string).
    MalformedField {
        /// The field's JSON path.
        field: &'static str,
    },
    /// The spec declared no phases, so a checkpoint of it cannot advance.
    EmptyPhases,
    /// The spec repeats a phase name, so its ledger cannot distinguish them.
    DuplicatePhase {
        /// The repeated phase name.
        name: String,
    },
    /// The checkpoint was written by a newer build.
    UnsupportedVersion {
        /// The version found on disk.
        found: i64,
        /// The highest this build writes.
        supported: i64,
    },
    /// A task settled without a checkpoint (an abort, fault or orphan), so
    /// there is no record state to read.
    NoCheckpoint {
        /// The settled outcome, e.g. `"aborted"`.
        outcome: &'static str,
    },
    /// A task settled `faulted`, and the fault carries the reason.
    TaskFaulted {
        /// The fault message recorded on the outcome.
        message: String,
    },
}

/// The wire name of a settled outcome that never reached its phases' end.
fn outcome_name(outcome: &TaskOutcome) -> &'static str {
    match outcome {
        TaskOutcome::Completed { .. } => "completed",
        TaskOutcome::Failed { .. } => "failed",
        TaskOutcome::Aborted { .. } => "aborted",
        TaskOutcome::Orphaned { .. } => "orphaned",
        TaskOutcome::Faulted { .. } => "faulted",
    }
}

impl std::fmt::Display for TaskCheckpointError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::MissingField { field } => write!(f, "task checkpoint is missing {field}"),
            Self::UnknownStatus { status } => {
                write!(f, "task checkpoint has an unknown status {status:?}")
            }
            Self::MalformedField { field } => {
                write!(f, "task checkpoint has a malformed {field}")
            }
            Self::EmptyPhases => {
                write!(f, "task checkpoint declares no phases")
            }
            Self::DuplicatePhase { name } => {
                write!(f, "task checkpoint repeats phase {name:?}")
            }
            Self::UnsupportedVersion { found, supported } => write!(
                f,
                "task checkpoint version {found} is newer than this build's {supported}"
            ),
            Self::NoCheckpoint { outcome } => write!(
                f,
                "task settled as {outcome} without reaching its phases, so it has no checkpoint"
            ),
            Self::TaskFaulted { message } => {
                write!(f, "task settled faulted: {message}")
            }
        }
    }
}

impl std::error::Error for TaskCheckpointError {}

// ─── the host seam ──────────────────────────────────────────────────────────

/// What a phase produced, as the host reports it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PhaseOutcome {
    /// How the phase ended.
    pub status: PhaseStatus,
    /// Turns the phase ran.
    pub turns: u64,
    /// Tokens the phase spent.
    pub tokens: u64,
    /// Free-form note recorded nowhere but the report stream (never the
    /// ledger: the ledger holds numbers so D2b/D4 can read them).
    pub note: Option<String>,
    /// Ask the task to sleep and continue after this instant (B4).
    ///
    /// `None` means "advance immediately". `Some(until)` commits the phase's
    /// result together with a `Sleeping` state, so the scheduler's own timer
    /// wakes the task at `until` — the same mechanism a schedule written at
    /// creation time uses, and the reason nothing detaches a process.
    ///
    /// The phase still records its spend first: a pause is a pause, not a
    /// refund, and the next phase must see what this one cost.
    pub pause_until: Option<i64>,
}

impl PhaseOutcome {
    /// An outcome for a phase that ran to completion.
    pub fn ran(turns: u64, tokens: u64) -> Self {
        Self {
            status: PhaseStatus::Ran,
            turns,
            tokens,
            note: None,
            pause_until: None,
        }
    }

    /// An outcome for a phase whose engine call failed.
    pub fn failed(turns: u64, tokens: u64, note: impl Into<String>) -> Self {
        Self {
            status: PhaseStatus::Failed,
            turns,
            tokens,
            note: Some(note.into()),
            pause_until: None,
        }
    }

    /// An outcome for a phase the user cancelled before it finished.
    ///
    /// Kept separate from [`Self::failed`] so a stop the user asked for is not
    /// reported as a provider fault, and so the record stays resumable: a
    /// cancelled attempt does not settle its phase.
    pub fn cancelled(turns: u64, tokens: u64) -> Self {
        Self {
            status: PhaseStatus::Cancelled,
            turns,
            tokens,
            note: None,
            pause_until: None,
        }
    }

    /// An outcome for a phase the task budget stopped before it could finish.
    ///
    /// Distinct from [`Self::failed`] so a spent task budget maps to
    /// [`TaskStatus::OutOfBudget`] rather than an ordinary failure.
    pub fn budget_exhausted(turns: u64, tokens: u64, note: impl Into<String>) -> Self {
        Self {
            status: PhaseStatus::BudgetExhausted,
            turns,
            tokens,
            note: Some(note.into()),
            pause_until: None,
        }
    }

    /// Have the task continue **at** `until` instead of immediately.
    ///
    /// The instant is absolute on the host's clock (the same one
    /// `TaskRuntime::now` reads), so a pause survives a restart without
    /// re-deriving a delay that has already partly elapsed.
    #[must_use]
    pub fn then_pause_until(mut self, until: i64) -> Self {
        self.pause_until = Some(until);
        self
    }
}

/// A boxed, `Send` future returning a phase outcome.
pub type PhaseRunFuture<'a> = pir_ai_types::BoxFuture<'a, Result<PhaseOutcome, String>>;

/// The host's agent call for one phase.
///
/// Declared here and implemented by the host (`pir-core`), because
/// `pir-durable` must not depend on the engine. It receives exactly the budget
/// that is **left**, which is what makes the task-wide budget a subtraction the
/// host does not have to remember.
pub trait PhaseRunner: Send + Sync {
    /// Run one phase against the agent with the remaining budget.
    fn run_phase<'a>(
        &'a self,
        phase: &'a TaskPhase,
        objective: &'a str,
        budget: &'a TaskBudget,
        checks: &'a [CheckSpec],
        context: Context,
    ) -> PhaseRunFuture<'a>;
}

/// The one phase name a record definition registers.
///
/// A record's phases are **data** (they come from the [`TaskSpec`]), so
/// registering one handler per declared phase would require rebuilding the
/// definition per task. Instead the definition registers this single dispatch
/// name, and the handler resolves the real phase from the checkpoint's spec and
/// attempt ledger. [`TaskCheckpoint::current_phase`] is that resolution.
pub const DISPATCH_PHASE: &str = "phase";

/// The task definition a host installs so the scheduler can run a
/// [`TaskSpec`].
///
/// Every phase dispatches through the **same** handler, which asks the
/// runner for the current phase's result. That is deliberate: the scheduler
/// dispatches by phase name, and a task's phases are data, so registering one
/// handler per phase would require the definition to be built per task.
/// A checkpoint-driven dispatch keeps the definition a constant.
///
/// `None` runner yields a [`PhaseStatus::Failed`] outcome naming the missing
/// wiring rather than panicking: a durable task that faults on every phase
/// would retry until the crash-loop guard parks it, which buries the real
/// cause.
pub fn task_record_task(
    runner: Option<std::sync::Arc<dyn PhaseRunner>>,
) -> Result<Task, TaskSpecError> {
    let builder = define_task(TASK_RECORD_KIND, TASK_RECORD_VERSION, |input| {
        // `input` is the `TaskCheckpoint::to_value` a host created the task
        // with; a caller that passed a bare spec gets a checkpoint built from
        // it, so both creation styles land in one shape.
        TaskCheckpoint::from_value(input)
            .map(|checkpoint| checkpoint.to_value())
            .unwrap_or_else(|_| input.clone())
    });
    // The phase set is fixed: the record's dispatch handler answers for any
    // phase in the checkpoint. Registering the spec's own names would need the
    // spec at definition time, which the harness opens once.
    let mut builder = builder.abort(record_abort_handler());
    for phase in RECORD_PHASES {
        builder = builder.phase(*phase, record_phase_handler(runner.clone()));
    }
    builder.build().map_err(|_| TaskSpecError::NoPhases)
}

/// Settle a durable abort mark as a readable cancellation outcome. Abort
/// handlers run outside the phase invocation's commit gate, so a phase that
/// races with cancellation cannot poison the record as a fault.
fn record_abort_handler() -> PhaseHandler {
    phase_handler(
        |task: &RunningTask, runtime: &TaskRuntime, context: Context| {
            let checkpoint = TaskCheckpoint::from_value(&task.checkpoint).ok();
            let reason = task.abort_reason.clone();
            let runtime = runtime.clone();
            Box::pin(async move {
                let result = runtime
                    .commit(
                        move |_tx, _running| {
                            let result = checkpoint.as_ref().map(TaskCheckpoint::to_value);
                            let reason = reason.clone();
                            Box::pin(async move {
                                Ok(Some(NextTaskState::Terminal {
                                    outcome: TaskOutcome::Aborted { reason, result },
                                }))
                            })
                        },
                        context,
                    )
                    .await;
                if let Err(error) = result {
                    let _ = runtime.report(format!("task abort commit failed: {error}"));
                }
            })
        },
    )
}

/// The phase names a record definition registers: just [`DISPATCH_PHASE`].
const RECORD_PHASES: &[&str] = &[DISPATCH_PHASE];

/// Dispatch one phase: resolve the checkpoint, ask the runner, commit.
fn record_phase_handler(runner: Option<std::sync::Arc<dyn PhaseRunner>>) -> PhaseHandler {
    phase_handler(
        move |task: &RunningTask, runtime: &TaskRuntime, context: Context| {
            let runner = runner.clone();
            let checkpoint = TaskCheckpoint::from_value(&task.checkpoint);
            let runtime = runtime.clone();
            Box::pin(async move {
                let checkpoint = match checkpoint {
                    Ok(checkpoint) => checkpoint,
                    Err(error) => {
                        let _ =
                            runtime.report(format!("task record checkpoint unreadable: {error}"));
                        // The checkpoint could not be read at all, so there is no
                        // ledger to commit. Settle `faulted` with the reason as
                        // the outcome error, so a `TaskRecordView::read` of the
                        // settled record reports WHY instead of "no checkpoint":
                        // an unreadable record is a fault, and a fault must say
                        // what happened.
                        commit_faulted(
                            &runtime,
                            format!("task record checkpoint unreadable: {error}"),
                            context,
                        )
                        .await;
                        return;
                    }
                };
                let Some(phase) = checkpoint.current_phase() else {
                    commit_terminal(&runtime, &checkpoint, context).await;
                    return;
                };
                if checkpoint.budget_is_exhausted() {
                    let next = checkpoint.record_phase(PhaseRecord {
                        phase: phase.name.clone(),
                        status: PhaseStatus::BudgetExhausted,
                        turns: 0,
                        tokens: 0,
                    });
                    commit_checkpoint(&runtime, &next, context).await;
                    return;
                }
                let Some(runner) = runner else {
                    let next = checkpoint.record_phase(PhaseRecord {
                        phase: phase.name.clone(),
                        status: PhaseStatus::Failed,
                        turns: 0,
                        tokens: 0,
                    });
                    let _ = runtime.report(
                        "task record has no PhaseRunner installed; the host must supply one",
                    );
                    commit_checkpoint(&runtime, &next, context).await;
                    return;
                };
                // A declared check is task acceptance, not a per-phase gate:
                // run it only after the final declared phase. Earlier phases
                // must be able to implement the work that the check observes.
                let is_final_phase = checkpoint
                    .phases()
                    .last()
                    .is_some_and(|candidate| candidate.name == phase.name);
                let checks = if is_final_phase {
                    checkpoint.checks()
                } else {
                    Vec::new()
                };
                let outcome = match runner
                    .run_phase(
                        &phase,
                        &checkpoint.objective,
                        &checkpoint.budget,
                        &checks,
                        context.clone(),
                    )
                    .await
                {
                    Ok(outcome) => outcome,
                    Err(error) => PhaseOutcome::failed(0, 0, error),
                };
                if let Some(note) = &outcome.note {
                    let _ = runtime.report(note.clone());
                }
                let next = checkpoint.record_phase(PhaseRecord {
                    phase: phase.name.clone(),
                    status: outcome.status,
                    turns: outcome.turns,
                    tokens: outcome.tokens,
                });
                // B4: a phase may ask to continue later instead of now. The
                // phase's spend is already in `next`, so the pause does not
                // refund it and the next phase sees what is left. A cancelled
                // attempt never pauses: the task is being stopped, not deferred.
                match outcome.pause_until {
                    Some(until)
                        if outcome.status != PhaseStatus::Cancelled
                            && !next.settle().is_terminal()
                            && !next.budget_is_exhausted() =>
                    {
                        commit_checkpoint_sleeping(&runtime, &next, until, context).await;
                    }
                    _ => commit_checkpoint(&runtime, &next, context).await,
                }
            })
        },
    )
}

/// Commit a checkpoint and put the task to sleep until `until` (B4).
///
/// The phase result and the sleep are **one** commit: `sleep_until` takes the
/// checkpoint to carry, so a crash between "phase recorded" and "sleep armed"
/// is impossible. Writing `Running` first and sleeping after would open exactly
/// that window, and a resumed task would immediately re-run the phase that just
/// asked to wait.
async fn commit_checkpoint_sleeping(
    runtime: &TaskRuntime,
    checkpoint: &TaskCheckpoint,
    until: i64,
    context: Context,
) {
    let report = format!(
        "task record: {} recorded, sleeping until {until}",
        checkpoint
            .attempts
            .last()
            .map(|record| record.phase.clone())
            .unwrap_or_default()
    );
    if let Err(error) = runtime
        .sleep_until(until, checkpoint.to_value(), context)
        .await
    {
        let _ = runtime.report(format!("{report}; sleep commit failed: {error}"));
    }
}

/// Commit a checkpoint, advancing to the next phase or to the terminal status.
async fn commit_checkpoint(runtime: &TaskRuntime, checkpoint: &TaskCheckpoint, context: Context) {
    let next = checkpoint.clone();
    let settle = next.settle();
    let report = format!(
        "task record: {} -> {} ({:?})",
        next.current_phase()
            .map(|phase| phase.name)
            .unwrap_or_else(|| "<all phases recorded>".to_owned()),
        settle.as_str(),
        next.budget
    );
    let result = runtime
        .commit(
            move |_tx, _running| {
                Box::pin(async move {
                    if settle.is_terminal() {
                        // Commit the COMPLETE checkpoint, carrying the settled
                        // status, not a bare receipt: a reader must see the same
                        // ledger shape from a finished task as from a live one.
                        Ok(Some(NextTaskState::Terminal {
                            outcome: TaskOutcome::Completed {
                                result: next.with_status(settle).to_value(),
                            },
                        }))
                    } else {
                        Ok(Some(NextTaskState::Running {
                            checkpoint: next.to_value(),
                        }))
                    }
                })
            },
            context,
        )
        .await;
    if let Err(error) = result {
        let _ = runtime.report(format!("{report}; commit failed: {error}"));
    }
}

/// Settle a record that has no phase left to dispatch.
///
/// The status is [`TaskCheckpoint::settle`]'s verdict, not the raw field: a
/// record whose phases are all recorded but whose stored status never advanced
/// (a malformed write) settles `verified`, and one with no declared phases
/// settles `failed` rather than claiming a success it never earned. Because the
/// checkpoint is complete, `TaskRecordView::read` can read it back like any
/// other settled record.
async fn commit_terminal(runtime: &TaskRuntime, checkpoint: &TaskCheckpoint, context: Context) {
    let settle = checkpoint.settle();
    let report = format!(
        "task record: <all phases recorded> -> {} ({:?})",
        settle.as_str(),
        checkpoint.budget
    );
    let final_checkpoint = checkpoint.with_status(settle);
    let result = runtime
        .commit(
            move |_tx, _running| {
                let final_checkpoint = final_checkpoint.clone();
                Box::pin(async move {
                    Ok(Some(NextTaskState::Terminal {
                        outcome: TaskOutcome::Completed {
                            result: final_checkpoint.to_value(),
                        },
                    }))
                })
            },
            context,
        )
        .await;
    if let Err(error) = result {
        let _ = runtime.report(format!("{report}; terminal commit failed: {error}"));
    }
}

/// Settle a record as `faulted` because its own state could not be read.
///
/// A fault is a settlement that says what went wrong; profiling it as a
/// `Completed` receipt of `"failed"` (the old shape) hid the reason and made the
/// record unreadable. The message rides the outcome's error, so a host that
/// only sees the durable record still learns why.
async fn commit_faulted(runtime: &TaskRuntime, message: String, context: Context) {
    let report = message.clone();
    let result = runtime
        .commit(
            move |_tx, _running| {
                let message = message.clone();
                Box::pin(async move {
                    Ok(Some(NextTaskState::Terminal {
                        outcome: TaskOutcome::Faulted {
                            error: crate::types::TaskOutcomeError {
                                message,
                                detail: None,
                            },
                        },
                    }))
                })
            },
            context,
        )
        .await;
    if let Err(error) = result {
        let _ = runtime.report(format!("{report}; fault commit failed: {error}"));
    }
}

// ─── reading a record back ──────────────────────────────────────────────────

/// The record's settled view, read from a committed [`TaskRecord`].
///
/// A reopen reads the same thing a live caller does, which is what makes B1's
/// acceptance test ("reload it from storage and see both phases") a statement
/// about durability rather than about memory.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TaskRecordView {
    /// The task's id.
    pub id: TaskId,
    /// The objective.
    pub objective: String,
    /// How the task stands.
    pub status: TaskStatus,
    /// What is left of the budget.
    pub budget: TaskBudget,
    /// The originally declared task budget; distinguishes an exhausted token
    /// cap from the zero sentinel used for an uncapped task.
    pub initial_budget: TaskBudget,
    /// The attempt ledger in completion order.
    pub attempts: Vec<PhaseRecord>,
    /// The lane name a host recorded, if any.
    pub lane: Option<String>,
}

impl TaskRecordView {
    /// Read a record's task state.
    ///
    /// A `Terminal`/`Completing` outcome carries the final checkpoint's JSON as
    /// its result; a live state carries its checkpoint. Both are read through
    /// the same [`TaskCheckpoint::from_value`], so a settled task's ledger is
    /// not stranded behind a different shape.
    pub fn read(record: &TaskRecord) -> Result<Self, TaskCheckpointError> {
        let value = match &record.state {
            TaskState::Pending { checkpoint }
            | TaskState::Running { checkpoint }
            | TaskState::Waiting { checkpoint, .. }
            | TaskState::Sleeping { checkpoint, .. } => checkpoint.clone(),
            TaskState::Completing { outcome } | TaskState::Terminal { outcome } => {
                match outcome {
                    TaskOutcome::Completed { result }
                    | TaskOutcome::Failed {
                        result: Some(result),
                        ..
                    }
                    | TaskOutcome::Aborted {
                        result: Some(result),
                        ..
                    } => result.clone(),
                    // A fault says what went wrong, and that reason is the
                    // most useful thing a caller can be handed. Report it
                    // plainly rather than as a generic "no checkpoint".
                    TaskOutcome::Faulted { error } => {
                        return Err(TaskCheckpointError::TaskFaulted {
                            message: error.message.clone(),
                        })
                    }
                    // Every other settled outcome is a task that did not reach
                    // its phases' end and carries no readable checkpoint.
                    other => {
                        return Err(TaskCheckpointError::NoCheckpoint {
                            outcome: outcome_name(other),
                        })
                    }
                }
            }
        };
        let checkpoint = TaskCheckpoint::from_value(&value)?;
        let initial_budget = checkpoint.initial_budget();
        Ok(Self {
            id: record.id,
            objective: checkpoint.objective,
            status: checkpoint.status,
            budget: checkpoint.budget,
            initial_budget,
            attempts: checkpoint.attempts,
            lane: checkpoint.lane,
        })
    }

    /// The phase names with a recorded result, in completion order.
    #[must_use]
    pub fn recorded_phases(&self) -> Vec<&str> {
        self.attempts
            .iter()
            .map(|attempt| attempt.phase.as_str())
            .collect()
    }
}
