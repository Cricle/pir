//! B1: the durable task record — objective, ordered phases, one task-wide
//! budget, and an attempt ledger that survives a reopen.
//!
//! B1's acceptance is deliberately engine-free: *"a unit test opens a task,
//! records two phases, reloads it from storage, and sees both phases."* So this
//! suite drives the record through a real [`TaskScheduler`] over a real
//! file-backed [`JsonlStorage`], with a stub [`PhaseRunner`] standing in for
//! the engine. Nothing here links against `pir-core` — that is B2's seam, and
//! it has its own suite (`tests/task_budget_spans_phases.rs`).
//!
//! What is pinned:
//!
//! | test | invariant |
//! |---|---|
//! | `two_phases_survive_a_reopen` | B1's literal acceptance: both phase results are read back from disk |
//! | `the_budget_is_debited_once_across_phases` | the task-wide budget is a subtraction, not a per-phase reset |
//! | `a_restart_keeps_the_debited_budget` | what a reopened record carries is what is LEFT (B2's finding: restoring the total hands back spent budget) |
//! | `an_exhausted_budget_refuses_the_next_phase` | the caller rule B2 pinned: the record refuses, the loop will not |
//! | `a_failed_phase_stops_the_task_with_its_ledger_intact` | the ledger records the failure, so D2b/D4 can read it |
//! | `an_unreadable_checkpoint_faults_instead_of_guessing` | a newer checkpoint version is refused, not mis-read |
//! | `the_lane_is_data_not_a_type` | a lane name survives as JSON, keeping `pir-durable` free of the mode plugin's vocabulary |

use std::sync::atomic::{AtomicI64, AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::Duration;

use serde_json::{json, Value};

use pir_durable::context::Context;
use pir_durable::harness::scheduler::{TaskScheduler, TaskSchedulerOptions};
use pir_durable::harness::settings::Settings;
use pir_durable::harness::task::{ErasedTask, Task};
use pir_durable::harness::task_record::{
    task_record_task, CheckSpec, PhaseOutcome, PhaseRecord, PhaseRunner, PhaseStatus, TaskBudget,
    TaskCheckpoint, TaskCheckpointError, TaskPhase, TaskRecordView, TaskSpec, TaskStatus,
    TASK_RECORD_KIND, TASK_RECORD_VERSION,
};
use pir_durable::ids::TaskId;
use pir_durable::session::facade::ConversationOwnership;
use pir_durable::session::transaction::{TaskOptions, TaskOwnership};
use pir_durable::storage::jsonl::JsonlStorage;
use pir_durable::types::{Storage, TaskOutcome, TaskRecord, TaskState};
use pir_durable::ConversationId;

// ── fake clock ─────────────────────────────────────────────────────────────

#[derive(Clone, Debug)]
struct Clock(Arc<AtomicI64>);

impl Clock {
    fn new(at: i64) -> Self {
        Self(Arc::new(AtomicI64::new(at)))
    }

    fn now(&self) -> i64 {
        self.0.load(Ordering::SeqCst)
    }

    /// Move the injected clock forward. B4's test needs a sleep to become due
    /// without waiting in real time, which is why the scheduler takes `now` as
    /// an input rather than reading `SystemTime` itself.
    fn advance(&self, by: i64) {
        self.0.fetch_add(by, Ordering::SeqCst);
    }
}

// ── stub runner ────────────────────────────────────────────────────────────

/// Holds phase calls at a chosen boundary, so a test can model "the process
/// died after phase N". Set through [`ScriptedRunner::pause_before`].
struct Pause {
    /// The call index that blocks (0-based).
    at: usize,
    /// The gatethe call waits on; the test releases it to finish the phase.
    gate: Arc<tokio::sync::Notify>,
}

/// A `PhaseRunner` that answers from a script, recording the budget each phase
/// was handed. This is the engine's stand-in: B1's acceptance must not need one.
#[derive(Clone)]
struct ScriptedRunner {
    /// One `(turns, tokens)` per call, consumed in order. A short script keeps
    /// returning the last entry.
    spends: Arc<std::sync::Mutex<Vec<(u64, u64)>>>,
    /// The status each call reports; defaults to `Ran`.
    status: Arc<std::sync::Mutex<PhaseStatus>>,
    /// Every budget the runner was handed, in call order.
    seen: Arc<std::sync::Mutex<Vec<TaskBudget>>>,
    /// How many phases were asked to run.
    calls: Arc<AtomicUsize>,
    /// An optional call boundary this runner holds at.
    pause: Arc<std::sync::Mutex<Option<Pause>>>,
    /// The instant the call at 0-based `pause_after` asks to continue at (B4).
    /// Scoped to one call index so the fixture can say "phase 1 pauses, phase 2
    /// does not" without a second runner type.
    pause_after: Arc<std::sync::Mutex<Option<(usize, i64)>>>,
}

impl Default for ScriptedRunner {
    fn default() -> Self {
        Self::new(vec![(1, 10)])
    }
}

impl ScriptedRunner {
    fn new(spends: Vec<(u64, u64)>) -> Self {
        Self {
            spends: Arc::new(std::sync::Mutex::new(spends)),
            status: Arc::new(std::sync::Mutex::new(PhaseStatus::Ran)),
            seen: Arc::default(),
            calls: Arc::new(AtomicUsize::new(0)),
            pause: Arc::new(std::sync::Mutex::new(None)),
            pause_after: Arc::new(std::sync::Mutex::new(None)),
        }
    }

    /// Have the call at 0-based `index` ask the task to continue at `until`.
    ///
    /// B4's fixture: the phase finishes, but the task must not advance until
    /// the clock reaches `until`. Later calls report no pause.
    fn pause_after_call(&self, index: usize, until: i64) {
        *self.pause_after.lock().unwrap() = Some((index, until));
    }

    /// Block the call at 0-based `index` until the returned gate is notified.
    ///
    /// A test uses this to leave a task parked exactly between two phases, with
    /// the first phase's result committed and the record still `running` — the
    /// state a crash there leaves on disk.
    fn pause_before(&self, index: usize) -> Arc<tokio::sync::Notify> {
        let gate = Arc::new(tokio::sync::Notify::new());
        *self.pause.lock().unwrap() = Some(Pause {
            at: index,
            gate: Arc::clone(&gate),
        });
        gate
    }

    fn with_status(status: PhaseStatus) -> Self {
        let runner = Self::new(vec![(1, 10)]);
        *runner.status.lock().unwrap() = status;
        runner
    }

    fn budgets_seen(&self) -> Vec<TaskBudget> {
        self.seen.lock().unwrap().clone()
    }

    fn calls(&self) -> usize {
        self.calls.load(Ordering::SeqCst)
    }
}

impl PhaseRunner for ScriptedRunner {
    fn run_phase<'a>(
        &'a self,
        _phase: &'a TaskPhase,
        _objective: &'a str,
        budget: &'a TaskBudget,
        _checks: &'a [CheckSpec],
        _context: Context,
    ) -> pir_durable::harness::task_record::PhaseRunFuture<'a> {
        Box::pin(async move {
            self.seen.lock().unwrap().push(*budget);
            let index = self.calls.fetch_add(1, Ordering::SeqCst);
            // Hold at the configured call boundary, if any: the fixture for
            // "the process died right before this phase".
            let pause = self
                .pause
                .lock()
                .unwrap()
                .as_ref()
                .map(|pause| (pause.at == index, Arc::clone(&pause.gate)));
            if let Some((true, gate)) = pause {
                gate.notified().await;
            }
            let (turns, tokens) = {
                let spends = self.spends.lock().unwrap();
                spends
                    .get(index)
                    .or_else(|| spends.last())
                    .copied()
                    .unwrap_or((0, 0))
            };
            // The B4 fixture: this call asks to continue later.
            let pause_until = self
                .pause_after
                .lock()
                .unwrap()
                .filter(|(at, _)| *at == index)
                .map(|(_, until)| until);
            Ok(PhaseOutcome {
                status: *self.status.lock().unwrap(),
                turns,
                tokens,
                note: None,
                pause_until,
            })
        })
    }
}

// ── world ──────────────────────────────────────────────────────────────────

/// A scheduler over file-backed storage, so a reopen is a real reopen.
struct World {
    dir: TempDir,
    storage: Arc<JsonlStorage>,
    scheduler: TaskScheduler,
    clock: Clock,
    conversation: ConversationId,
}

impl World {
    async fn open(dir: TempDir, runner: Option<Arc<dyn PhaseRunner>>) -> Self {
        let storage = Arc::new(
            JsonlStorage::open(dir.path())
                .await
                .expect("open jsonl storage"),
        );
        let clock = Clock::new(1_000);
        let task = task_record_task(runner).expect("build the task record definition");
        Self::with_task(dir, storage, clock, task).await
    }

    async fn with_task(dir: TempDir, storage: Arc<JsonlStorage>, clock: Clock, task: Task) -> Self {
        let clock_for_now = clock.clone();
        let settings = Settings::default();
        let options = TaskSchedulerOptions {
            now: Some(Arc::new(move || clock_for_now.now())),
            settings: Some(Arc::new(move || settings.clone())),
            ..TaskSchedulerOptions::default()
        };
        let storage_dyn: Arc<dyn Storage> = storage.clone();
        let scheduler = TaskScheduler::open_with(options, storage_dyn, vec![task])
            .await
            .expect("open scheduler");
        let conversation = scheduler
            .session()
            .create_conversation(
                ConversationOwnership::Ownerless,
                None,
                Context::background(),
            )
            .await
            .expect("create conversation")
            .id;
        Self {
            dir,
            storage,
            scheduler,
            clock,
            conversation,
        }
    }

    fn conversation(&self) -> ConversationId {
        self.conversation
    }

    /// Create a record task of `kind` from `spec`.
    async fn create(&self, spec: &TaskSpec) -> TaskId {
        spec.validate().expect("a valid spec");
        let catalogue = self.scheduler.catalogue().snapshot();
        let definition = catalogue
            .task(TASK_RECORD_KIND)
            .expect("definition installed");
        self.scheduler
            .create_task(
                &definition,
                TaskCheckpoint::start(spec).to_value(),
                TaskOptions {
                    trace: None,
                    conversation_id: Some(self.conversation()),
                    ownership: TaskOwnership::Conversation,
                    background: false,
                    abandon_on_restart: false,
                    submission_ids: Vec::new(),
                },
            )
            .await
            .expect("create task")
    }

    async fn record(&self, id: TaskId) -> TaskRecord {
        self.scheduler
            .get_task(id)
            .await
            .expect("read task")
            .expect("task exists")
    }

    async fn wait_terminal(&self, id: TaskId) -> TaskRecord {
        let settled =
            tokio::time::timeout(Duration::from_secs(10), self.scheduler.wait_for_task(id))
                .await
                .unwrap_or_else(|_| panic!("task {id} did not settle within 10s"))
                .expect("wait for task");
        assert!(
            matches!(settled.state, TaskState::Terminal { .. }),
            "task {id} is {:?}, not terminal",
            settled.state
        );
        settled
    }

    /// Run to a settled status.
    async fn run_to_terminal(&self, id: TaskId) -> TaskRecordView {
        self.scheduler.resume();
        let record = self.wait_terminal(id).await;
        TaskRecordView::read(&record).expect("the settled record reads back")
    }

    /// Close the scheduler the way a process exit does, then reopen over the
    /// same directory.
    async fn reopen(self) -> Self {
        // `join` writes stopped tasks back `pending` — that IS what a close
        // does to the scheduler. The backend is closed separately, which is
        // what makes the reload a reload.
        self.scheduler.join().await;
        self.storage.close().await.expect("close storage");
        drop(self.scheduler);
        drop(self.storage);
        let dir = self.dir;
        let storage = Arc::new(
            JsonlStorage::open(dir.path())
                .await
                .expect("reopen jsonl storage"),
        );
        let task = task_record_task(None).expect("build the definition");
        Self::with_task(dir, storage, Clock::new(self.clock.now()), task).await
    }

    /// Reopen the same way, but with a runner installed — the shape a resume
    /// needs, since the process that did the work is gone.
    async fn reopen_with(self, runner: Arc<dyn PhaseRunner>) -> Self {
        self.scheduler.join().await;
        self.storage.close().await.expect("close storage");
        drop(self.scheduler);
        drop(self.storage);
        let dir = self.dir;
        let storage = Arc::new(
            JsonlStorage::open(dir.path())
                .await
                .expect("reopen jsonl storage"),
        );
        let task = task_record_task(Some(runner)).expect("build the definition");
        Self::with_task(dir, storage, Clock::new(self.clock.now()), task).await
    }
}

// ── a temp dir ─────────────────────────────────────────────────────────────

/// A directory removed on drop.
struct TempDir(std::path::PathBuf);

impl TempDir {
    fn new(name: &str) -> Self {
        let path = std::env::temp_dir().join(format!(
            "pir-task-record-{name}-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0)
        ));
        std::fs::create_dir_all(&path).expect("create temp dir");
        Self(path)
    }

    fn path(&self) -> &std::path::Path {
        &self.0
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

// ── the spec under test ────────────────────────────────────────────────────

fn two_phase_spec() -> TaskSpec {
    TaskSpec::new(
        "add a parser and its test",
        vec![
            TaskPhase::new("implement", "write the parser"),
            TaskPhase::new("verify", "run the parser tests"),
        ],
    )
    .with_budget(TaskBudget {
        max_turns: 20,
        max_tokens: 1_000,
    })
    .with_checks(vec![CheckSpec::new("cargo test", "/work/project")])
}

// ── B1's acceptance ────────────────────────────────────────────────────────

/// The literal acceptance: open a task, record two phases, reload it from
/// storage, and see both phases.
#[tokio::test]
async fn two_phases_survive_a_reopen() {
    let runner = Arc::new(ScriptedRunner::new(vec![(2, 300), (3, 250)]));
    let world = World::open(TempDir::new("two-phases"), Some(runner.clone())).await;
    let spec = two_phase_spec();
    let id = world.create(&spec).await;

    let settled = world.run_to_terminal(id).await;
    assert_eq!(
        settled.status,
        TaskStatus::Verified,
        "both phases ran and no check was reported failing: {settled:?}"
    );
    assert_eq!(runner.calls(), 2, "one engine call per phase");
    assert_eq!(
        settled.recorded_phases(),
        vec!["implement", "verify"],
        "the ledger records both phases in completion order"
    );

    // Reopen from disk and read the SAME ledger.
    let world = world.reopen().await;
    let record = world.record(id).await;
    let reloaded = TaskRecordView::read(&record).expect("the reloaded record reads back");
    assert_eq!(
        reloaded.recorded_phases(),
        vec!["implement", "verify"],
        "both phases are still there after a reopen: {reloaded:?}"
    );
    assert_eq!(reloaded.objective, spec.objective);
    assert_eq!(reloaded.status, TaskStatus::Verified);
}

/// The task-wide budget is a subtraction across phases, never a per-phase
/// reset. This is the arithmetic B2 proved the engine will not do for us.
#[tokio::test]
async fn the_budget_is_debited_once_across_phases() {
    let runner = Arc::new(ScriptedRunner::new(vec![(2, 300), (3, 250)]));
    let world = World::open(TempDir::new("budget"), Some(runner.clone())).await;
    let id = world.create(&two_phase_spec()).await;
    let settled = world.run_to_terminal(id).await;

    // Phase 1 was handed the total; phase 2 the remainder.
    assert_eq!(
        runner.budgets_seen(),
        vec![
            TaskBudget {
                max_turns: 20,
                max_tokens: 1_000
            },
            TaskBudget {
                max_turns: 18,
                max_tokens: 700
            },
        ],
        "each phase is handed what is LEFT, not the task total"
    );

    // 20 - 2 - 3 turns, 1000 - 300 - 250 tokens.
    assert_eq!(
        settled.budget,
        TaskBudget {
            max_turns: 15,
            max_tokens: 450
        },
        "the settled budget accounts for both phases exactly once"
    );
}

/// A restart must not hand back budget that was already spent.
///
/// This is the requirement B2's go/no-go test surfaced: the checkpoint carries
/// the **debited** budget, so a reopen sees what is left. A record that stored
/// the original total would silently double a task's allowance on every crash.
///
/// The restart is modelled directly rather than by racing a scheduler: the task
/// is created with a checkpoint that already has phase 1 committed, which is
/// exactly the state a crash after phase 1 leaves on disk. Racing the scheduler
/// would test the race, not the durability.
#[tokio::test]
async fn a_restart_keeps_the_debited_budget() {
    let world = World::open(TempDir::new("restart"), None).await;
    let spec = two_phase_spec();

    // The state a crash after phase 1 leaves behind: one phase recorded, the
    // budget already debited, the task still `running` and not terminal.
    let after_phase_one = TaskCheckpoint::start(&spec).record_phase(PhaseRecord {
        phase: "implement".to_owned(),
        status: PhaseStatus::Ran,
        turns: 5,
        tokens: 400,
    });
    assert_eq!(
        after_phase_one.budget,
        TaskBudget {
            max_turns: 15,
            max_tokens: 600
        },
        "the record debits as it records, so the saved checkpoint is already debited"
    );
    assert_eq!(after_phase_one.status, TaskStatus::Running);
    assert_eq!(
        after_phase_one.current_phase().map(|phase| phase.name),
        Some("verify".to_owned())
    );

    let catalogue = world.scheduler.catalogue().snapshot();
    let definition = catalogue
        .task(TASK_RECORD_KIND)
        .expect("definition installed");
    let id = world
        .scheduler
        .create_task(
            &definition,
            after_phase_one.to_value(),
            TaskOptions {
                trace: None,
                conversation_id: Some(world.conversation()),
                ownership: TaskOwnership::Conversation,
                background: false,
                abandon_on_restart: false,
                submission_ids: Vec::new(),
            },
        )
        .await
        .expect("create the interrupted task");

    // Reopen the process and read what a resumed run would continue from.
    let world = world.reopen().await;
    let record = world.record(id).await;
    let view = TaskRecordView::read(&record).expect("reads back");
    assert_eq!(
        view.budget,
        TaskBudget {
            max_turns: 15,
            max_tokens: 600
        },
        "a reopen must not restore the original 20 turns / 1000 tokens"
    );
    assert_eq!(
        view.recorded_phases(),
        vec!["implement"],
        "the spent phase is still recorded"
    );
    assert_eq!(
        view.status,
        TaskStatus::Running,
        "the task is still in flight, not settled by the restart"
    );
}

/// B3: the budget survives a restart — the resumed task continues from what is
/// left, and the turn counter does not reset.
///
/// The crash is real, not modelled: a runner holds phase 2 at its call
/// boundary, so phase 1's result is committed and the record is `running` when
/// the process's scheduler is joined and dropped. The store is closed and
/// reopened from disk, then the resume is driven to completion by a second
/// runner — a different object, standing in for the new process.
#[tokio::test]
async fn a_restarted_task_resumes_on_the_debited_budget() {
    // Phase 1 spends 5 turns / 400 tokens of the spec's 20 / 1000.
    let first = Arc::new(ScriptedRunner::new(vec![(5, 400), (3, 250)]));
    let world = World::open(TempDir::new("resume"), Some(first.clone())).await;
    let id = world.create(&two_phase_spec()).await;

    // Hold phase 2 before it spends anything: that is the crash point.
    let gate = first.pause_before(1);
    world.scheduler.resume();

    // Phase 1 must commit and the record must reach `running` with phase 2
    // pending — otherwise the hold never took and the test proves nothing.
    let mut at_crash_point = false;
    for _ in 0..500 {
        let record = world.record(id).await;
        if let Ok(view) = TaskRecordView::read(&record) {
            if view.attempts.len() == 1 {
                at_crash_point = true;
                assert_eq!(
                    view.budget,
                    TaskBudget {
                        max_turns: 15,
                        max_tokens: 600
                    },
                    "the crash point must be past the debit, not before it"
                );
                assert_eq!(view.status, TaskStatus::Running);
                assert_eq!(
                    view.recorded_phases(),
                    vec!["implement"],
                    "phase 2 must not have run yet"
                );
                break;
            }
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert!(at_crash_point, "phase 1 never committed its result");
    assert_eq!(first.calls(), 2, "phase 2 was entered and is being held");

    // Release the hold so the in-flight phase can finish instead of leaving a
    // task wedged in a dropped scheduler.
    gate.notify_one();

    // The process goes away: join writes the stopped task back, close seals the
    // log, and both handles drop.
    let world = world
        .reopen_with(Arc::new(ScriptedRunner::new(vec![(0, 0)])))
        .await;

    // What the resumed run reads: the debited budget and one spent phase.
    let record = world.record(id).await;
    let resumed = TaskRecordView::read(&record).expect("reads back");
    assert_eq!(
        resumed.budget,
        TaskBudget {
            max_turns: 15,
            max_tokens: 600
        },
        "the restart must not hand back the spent 5 turns / 400 tokens"
    );
    assert_eq!(
        resumed.recorded_phases().len(),
        1,
        "the turn counter did not reset: one phase is still on the ledger"
    );

    // Drive the resumed task to completion. Phase 2 here spends nothing, so the
    // final budget proves the arithmetic continued from the debited value.
    world.scheduler.resume();
    let settled = world.wait_terminal(id).await;
    let view = TaskRecordView::read(&settled).expect("the settled record reads back");
    assert_eq!(
        view.recorded_phases(),
        vec!["implement", "verify"],
        "the resumed run completed the remaining phase: {view:?}"
    );
    assert_eq!(
        view.status,
        TaskStatus::Verified,
        "a resumed task that finishes its phases is verified: {view:?}"
    );
    assert_eq!(
        view.budget,
        TaskBudget {
            max_turns: 15,
            max_tokens: 600
        },
        "no budget was reset or re-spent by the restart"
    );
}

/// The caller rule: when the budget is gone the record refuses the next phase
/// instead of running it. The engine will not enforce this (B2), so the record
/// must.
#[tokio::test]
async fn an_exhausted_budget_refuses_the_next_phase() {
    // 2 turns total for two phases, each asking for 2: the second is refused.
    let spec = TaskSpec::new(
        "tight budget",
        vec![
            TaskPhase::new("first", "one"),
            TaskPhase::new("second", "two"),
        ],
    )
    .with_budget(TaskBudget {
        max_turns: 2,
        max_tokens: 100,
    });
    let runner = Arc::new(ScriptedRunner::new(vec![(2, 50)]));
    let world = World::open(TempDir::new("exhausted"), Some(runner.clone())).await;
    let id = world.create(&spec).await;
    let settled = world.run_to_terminal(id).await;

    assert_eq!(
        runner.calls(),
        1,
        "phase 2 must not be handed to the engine once the turns are gone"
    );
    assert_eq!(
        settled.status,
        TaskStatus::OutOfBudget,
        "an exhausted budget is its own status, not a silent success: {settled:?}"
    );
    assert_eq!(
        settled.attempts.last().map(|attempt| attempt.status),
        Some(PhaseStatus::BudgetExhausted),
        "the refusal is in the ledger so D4 can count it"
    );
}

#[test]
fn uncapped_turn_budget_stays_uncapped_between_phases() {
    let spec = TaskSpec::new(
        "unlimited turns",
        vec![
            TaskPhase::new("first", "one"),
            TaskPhase::new("second", "two"),
        ],
    );
    let checkpoint = TaskCheckpoint::start(&spec).record_phase(PhaseRecord {
        phase: "first".to_owned(),
        status: PhaseStatus::Ran,
        turns: 3,
        tokens: 50,
    });

    assert_eq!(checkpoint.budget.max_turns, u64::MAX);
    assert_eq!(checkpoint.status, TaskStatus::Running);
}

#[test]
fn legacy_uncapped_turn_budget_recovers_from_the_attempt_ledger() {
    let spec = TaskSpec::new(
        "legacy unlimited turns",
        vec![
            TaskPhase::new("first", "one"),
            TaskPhase::new("second", "two"),
            TaskPhase::new("third", "three"),
        ],
    );
    let mut checkpoint = TaskCheckpoint::start(&spec);
    checkpoint
        .spec
        .as_object_mut()
        .expect("checkpoint spec object")
        .remove("initialBudget");
    checkpoint.budget.max_turns = u64::MAX - 3;
    checkpoint.attempts.push(PhaseRecord {
        phase: "first".to_owned(),
        status: PhaseStatus::Ran,
        turns: 3,
        tokens: 0,
    });
    let resumed = TaskCheckpoint::from_value(&checkpoint.to_value()).expect("legacy checkpoint");
    let next = resumed.record_phase(PhaseRecord {
        phase: "second".to_owned(),
        status: PhaseStatus::Ran,
        turns: 2,
        tokens: 0,
    });

    assert_eq!(next.budget.max_turns, u64::MAX);
    assert_eq!(next.status, TaskStatus::Running);
}

#[tokio::test]
async fn an_exactly_spent_token_cap_refuses_the_next_phase() {
    let spec = TaskSpec::new(
        "exact token budget",
        vec![
            TaskPhase::new("first", "one"),
            TaskPhase::new("second", "two"),
        ],
    )
    .with_budget(TaskBudget {
        max_turns: 20,
        max_tokens: 100,
    });
    let runner = Arc::new(ScriptedRunner::new(vec![(1, 100)]));
    let world = World::open(TempDir::new("exact-token-budget"), Some(runner.clone())).await;
    let id = world.create(&spec).await;
    let settled = world.run_to_terminal(id).await;

    assert_eq!(runner.calls(), 1, "phase 2 must not exceed the token cap");
    assert_eq!(settled.status, TaskStatus::OutOfBudget);
    assert_eq!(settled.budget.max_tokens, 0);
    assert_eq!(settled.initial_budget.max_tokens, 100);
    assert_eq!(
        settled.attempts.last().map(|attempt| attempt.status),
        Some(PhaseStatus::BudgetExhausted)
    );
}

/// A failed phase stops the task with its ledger intact — the input D2b and D4
/// read.
#[tokio::test]
async fn a_failed_phase_stops_the_task_with_its_ledger_intact() {
    let runner = Arc::new(ScriptedRunner::with_status(PhaseStatus::Failed));
    let world = World::open(TempDir::new("failed"), Some(runner.clone())).await;
    let id = world.create(&two_phase_spec()).await;
    let settled = world.run_to_terminal(id).await;

    assert_eq!(settled.status, TaskStatus::Failed);
    assert_eq!(
        runner.calls(),
        1,
        "a failed phase does not advance to the next one"
    );
    assert_eq!(
        settled.recorded_phases(),
        vec!["implement"],
        "the failure is recorded, not swallowed"
    );
}

/// A checkpoint from a newer build is refused rather than guessed at.
#[tokio::test]
async fn an_unreadable_checkpoint_faults_instead_of_guessing() {
    let newer = json!({
        "version": TASK_RECORD_VERSION + 1,
        "objective": "from the future",
        "spec": { "phases": [], "checks": [] },
        "budget": { "maxTurns": 1, "maxTokens": 1 },
        "attempts": [],
        "status": "running",
    });
    let error = TaskCheckpoint::from_value(&newer).expect_err("a newer version is refused");
    assert_eq!(
        error,
        TaskCheckpointError::UnsupportedVersion {
            found: TASK_RECORD_VERSION + 1,
            supported: TASK_RECORD_VERSION,
        }
    );

    // And the refusal is not a panic path inside a running task: a record whose
    // checkpoint cannot be read settles `failed` with the reason reported.
    let spec = two_phase_spec();
    let checkpoint = TaskCheckpoint::start(&spec);
    let mut value = checkpoint.to_value();
    value["version"] = json!(TASK_RECORD_VERSION + 1);
    let runner = Arc::new(ScriptedRunner::new(vec![(1, 1)]));
    let world = World::open(TempDir::new("future"), Some(runner.clone())).await;
    let catalogue = world.scheduler.catalogue().snapshot();
    let definition = catalogue
        .task(TASK_RECORD_KIND)
        .expect("definition installed");
    let id = world
        .scheduler
        .create_task(
            &definition,
            value,
            TaskOptions {
                trace: None,
                conversation_id: Some(world.conversation()),
                ownership: TaskOwnership::Conversation,
                background: false,
                abandon_on_restart: false,
                submission_ids: Vec::new(),
            },
        )
        .await
        .expect("create task");
    world.scheduler.resume();
    let record = world.wait_terminal(id).await;
    assert!(
        matches!(record.state, TaskState::Terminal { .. }),
        "an unreadable checkpoint settles instead of looping: {:?}",
        record.state
    );
    assert_eq!(runner.calls(), 0, "no phase was dispatched");
}

/// The lane lives in the record as **data**, which is what lets `pir-durable`
/// stay free of the mode plugin's vocabulary.
#[tokio::test]
async fn the_lane_is_data_not_a_type() {
    let spec = two_phase_spec();
    let mut checkpoint = TaskCheckpoint::start(&spec);
    checkpoint.lane = Some("verified-normal".to_owned());
    checkpoint.lane_reason = Some("small task with a declared check".to_owned());

    let value = checkpoint.to_value();
    assert_eq!(value["lane"], json!("verified-normal"));
    assert_eq!(
        value["laneReason"],
        json!("small task with a declared check")
    );

    let read = TaskCheckpoint::from_value(&value).expect("round trip");
    assert_eq!(read.lane.as_deref(), Some("verified-normal"));
    assert_eq!(
        read.lane_reason.as_deref(),
        Some("small task with a declared check")
    );
}

/// The checkpoint's spec is complete enough to dispatch after a reopen: the
/// phase instructions and the checks are all there.
#[tokio::test]
async fn a_reopened_checkpoint_still_knows_its_phases_and_checks() {
    let spec = two_phase_spec();
    let checkpoint = TaskCheckpoint::start(&spec);
    let read = TaskCheckpoint::from_value(&checkpoint.to_value()).expect("round trip");

    assert_eq!(
        read.phases(),
        spec.phases,
        "phase names and instructions survive the round trip"
    );
    assert_eq!(read.checks(), spec.checks, "declared checks survive");
    assert_eq!(
        read.current_phase().map(|phase| phase.name),
        Some("implement".to_owned()),
        "a fresh record dispatches its first phase"
    );
}

/// The record's vocabulary never mentions a mode or a lane type: the crate has
/// no edge to `pir-builtin-mode`, and this is the compile-time proof that the
/// neutral surface is enough.
#[tokio::test]
async fn the_record_keeps_its_neutral_surface() {
    // `TaskSpec` is `Send + Sync` and owned data only, so a host can build one
    // from any lane decision without importing this crate's dependency graph.
    fn assert_owned<T: Send + Sync + 'static>() {}
    assert_owned::<TaskSpec>();
    assert_owned::<TaskBudget>();
    assert_owned::<CheckSpec>();
    assert_owned::<TaskCheckpoint>();

    // Statuses are plain enums with stable wire spellings, so a host stores a
    // lane *name* rather than a lane *type*.
    for status in [
        TaskStatus::Running,
        TaskStatus::Verified,
        TaskStatus::Unverified,
        TaskStatus::OutOfBudget,
        TaskStatus::Failed,
    ] {
        assert_eq!(TaskStatus::from_wire(status.as_str()), Some(status));
    }
    for status in [
        PhaseStatus::Ran,
        PhaseStatus::CheckFailed,
        PhaseStatus::BudgetExhausted,
        PhaseStatus::Failed,
    ] {
        assert_eq!(PhaseStatus::from_wire(status.as_str()), Some(status));
    }
}

/// A phase that never advances must still be a definition the scheduler can
/// build: the record registers one dispatch handler, not one per phase.
#[tokio::test]
async fn the_definition_is_a_constant_not_per_task() {
    let first = task_record_task(None).expect("builds");
    let second = task_record_task(None).expect("builds again");
    assert_eq!(first.definition().name, TASK_RECORD_KIND);
    assert_eq!(second.definition().name, TASK_RECORD_KIND);
    assert_eq!(
        first.definition().version,
        TASK_RECORD_VERSION,
        "the definition version tracks the checkpoint version"
    );
    // The dispatch handler is the same for every task: the phase comes from the
    // checkpoint, so a definition does not have to be rebuilt per spec.
    assert_eq!(
        first.definition().phases.keys().collect::<Vec<_>>(),
        second.definition().phases.keys().collect::<Vec<_>>()
    );
}

/// A spec the scheduler could not run is refused at build time, with a reason,
/// rather than as a scheduler fault later.
#[tokio::test]
async fn an_unrunnable_spec_is_refused_up_front() {
    let no_phases = TaskSpec::new("nothing to do", Vec::new());
    assert_eq!(
        no_phases.validate(),
        Err(pir_durable::harness::task_record::TaskSpecError::NoPhases)
    );

    let blank = TaskSpec::new("blank", vec![TaskPhase::new("  ", "an instruction")]);
    assert!(matches!(
        blank.validate(),
        Err(pir_durable::harness::task_record::TaskSpecError::EmptyPhaseName { .. })
    ));

    let too_many = TaskSpec::new(
        "many",
        (0..pir_durable::harness::task_record::TASK_RECORD_MAX_PHASES + 1)
            .map(|index| TaskPhase::new(format!("p{index}"), "x"))
            .collect(),
    );
    assert!(matches!(
        too_many.validate(),
        Err(pir_durable::harness::task_record::TaskSpecError::TooManyPhases { .. })
    ));
}

// ── keep the unused-helper lints honest ────────────────────────────────────

/// `PhaseRecord` is part of the public ledger surface; this keeps its
/// construction covered so a field rename cannot land unreferenced.
#[tokio::test]
async fn a_phase_record_round_trips_through_the_checkpoint() {
    let spec = two_phase_spec();
    let checkpoint = TaskCheckpoint::start(&spec);
    let next = checkpoint.record_phase(PhaseRecord {
        phase: "implement".to_owned(),
        status: PhaseStatus::Ran,
        turns: 2,
        tokens: 300,
    });
    let read = TaskCheckpoint::from_value(&next.to_value()).expect("round trip");
    assert_eq!(read.attempts.len(), 1);
    assert_eq!(
        read.attempts[0],
        PhaseRecord {
            phase: "implement".to_owned(),
            status: PhaseStatus::Ran,
            turns: 2,
            tokens: 300,
        }
    );
    assert_eq!(
        read.current_phase().map(|phase| phase.name),
        Some("verify".to_owned()),
        "recording a phase advances the current one"
    );
}

/// A checkpoint without declared phases is malformed, not an empty successful
/// task. It must be rejected before `settle()` can turn it into `Verified`.
#[test]
fn an_empty_spec_is_rejected_instead_of_reading_as_verified() {
    let value = json!({
        "version": TASK_RECORD_VERSION,
        "objective": "empty",
        "spec": Value::Null,
        "budget": { "maxTurns": 1, "maxTokens": 0 },
        "attempts": [],
        "status": "running",
    });
    assert!(matches!(
        TaskCheckpoint::from_value(&value),
        Err(TaskCheckpointError::MissingField {
            field: "spec.phases"
        })
    ));

    // A present-but-empty list and a partially described phase are refused for
    // the same reason: "no work" must never become "work verified".
    let mut empty_list = value.clone();
    empty_list["spec"] = json!({ "phases": [] });
    assert!(matches!(
        TaskCheckpoint::from_value(&empty_list),
        Err(TaskCheckpointError::EmptyPhases)
    ));
    let mut half_phase = value.clone();
    half_phase["spec"] = json!({ "phases": [{ "name": "only-a-name" }] });
    assert!(matches!(
        TaskCheckpoint::from_value(&half_phase),
        Err(TaskCheckpointError::MalformedField {
            field: "spec.phases[].instruction"
        })
    ));

    // Duplicate names would let one `Ran` entry satisfy two phases.
    let mut duplicates = value.clone();
    duplicates["spec"] = json!({ "phases": [
        { "name": "same", "instruction": "one" },
        { "name": "same", "instruction": "two" }
    ] });
    assert!(matches!(
        TaskCheckpoint::from_value(&duplicates),
        Err(TaskCheckpointError::DuplicatePhase { name }) if name == "same"
    ));
}

/// The scheduler-facing phase set of a record definition is a single dispatch
/// handler, so every spec shares one definition and an abort handler stays
/// optional.
#[tokio::test]
async fn the_dispatch_handler_is_shared_across_declarations() {
    let task = task_record_task(None).expect("builds");
    assert!(
        !task.definition().phases.is_empty(),
        "a record definition must register the dispatch phase"
    );
    // A handler that reports the absent runner rather than panicking is the
    // shape the tests above rely on; nothing here needs the runner installed to
    // build a definition.
    let task_with_runner = task_record_task(Some(Arc::new(ScriptedRunner::new(vec![(1, 1)]))))
        .expect("builds with a runner");
    assert_eq!(
        task.definition().phases.len(),
        task_with_runner.definition().phases.len(),
        "installing a runner does not change the phase set"
    );
    assert!(
        task.abort_handler().is_some(),
        "a record definition must install the abort handler that settles a \
         cancellation instead of faulting"
    );
}

/// A cancellation reaches the record as a readable `Aborted` outcome with the
/// checkpoint preserved, not as a fault that loses the attempt ledger.
#[tokio::test]
async fn an_aborted_task_settles_readable_not_faulted() {
    let runner = Arc::new(ScriptedRunner::new(vec![(1, 10), (1, 10)]));
    let world = World::open(TempDir::new("abort"), Some(runner.clone())).await;
    let id = world.create(&two_phase_spec()).await;
    let gate = runner.pause_before(1);
    world.scheduler.resume();

    // Wait until phase 1 committed and phase 2 is held inside the runner.
    let _ = wait_for_state(&world, id, |record| {
        TaskRecordView::read(record).is_ok_and(|view| view.attempts.len() == 1)
    })
    .await;
    // `abort` waits for the ordinary invocation to end, and the runner is
    // holding it. Release the hold as soon as the durable mark lands, then
    // let the abort invocation settle the record.
    let abort = world.scheduler.abort(id);
    let release = async {
        let _ = wait_for_state(&world, id, |record| record.abort_requested).await;
        gate.notify_one();
    };
    let (abort, ()) = tokio::join!(abort, release);
    abort.expect("abort the task");

    let record = world.wait_terminal(id).await;
    assert!(
        matches!(
            record.state,
            TaskState::Terminal {
                outcome: TaskOutcome::Aborted { .. }
            }
        ),
        "cancellation must settle Aborted, got {:?}",
        record.state
    );
    let view = TaskRecordView::read(&record).expect("aborted record reads its checkpoint");
    assert_eq!(
        view.status,
        TaskStatus::Running,
        "the cancelled phase is still owed"
    );
    assert_eq!(view.attempts.len(), 1, "phase 1's result survives");
}

/// An explicit `abort` is a terminal receipt, not a resume point.
///
/// `Scheduler::join` (a process stop) writes a running task back `pending`, so
/// `--task-id` re-dispatches the interrupted phase — that path is
/// `a_restarted_task_resumes_on_the_debited_budget`. An explicit `abort`
/// instead settles `Terminal/Aborted`, and terminal records are immutable, so
/// a reopened store must report that verdict rather than silently running the
/// owed phase again. Pinning the difference keeps the two cancellation paths
/// from drifting into one another.
#[tokio::test]
async fn an_aborted_task_is_terminal_on_resume_not_redispatched() {
    let runner = Arc::new(ScriptedRunner::new(vec![(1, 10), (1, 10)]));
    let world = World::open(TempDir::new("abort-resume"), Some(runner.clone())).await;
    let id = world.create(&two_phase_spec()).await;
    let gate = runner.pause_before(1);
    world.scheduler.resume();
    let _ = wait_for_state(&world, id, |record| {
        TaskRecordView::read(record).is_ok_and(|view| view.attempts.len() == 1)
    })
    .await;
    let abort = world.scheduler.abort(id);
    let release = async {
        let _ = wait_for_state(&world, id, |record| record.abort_requested).await;
        gate.notify_one();
    };
    let (abort, ()) = tokio::join!(abort, release);
    abort.expect("abort the task");
    let _ = world.wait_terminal(id).await;

    // Reopen with a runner that WOULD run both phases if the record were
    // dispatchable again.
    let resumed = Arc::new(ScriptedRunner::new(vec![(1, 10), (1, 10)]));
    let world = world.reopen_with(resumed.clone()).await;
    world.scheduler.resume();
    let record = world.scheduler.wait_for_task(id).await.expect("reopen");

    assert!(
        matches!(
            record.state,
            TaskState::Terminal {
                outcome: TaskOutcome::Aborted { .. }
            }
        ),
        "an aborted task stays Aborted across a reopen, got {:?}",
        record.state
    );
    assert_eq!(
        resumed.calls(),
        0,
        "an aborted task must not re-dispatch a phase on resume"
    );
    let view = TaskRecordView::read(&record).expect("the receipt carries its checkpoint");
    assert_eq!(
        view.recorded_phases(),
        vec!["implement"],
        "the receipt preserves the ledger it settled with"
    );
}

/// A task parked at the restart limit must not make a waiter hang.
///
/// Nothing dispatches a parked task until `retry_task()` clears its count, so
/// `wait_for_task` would block forever — the `pir task --task-id` hang on a
/// store whose task was cut off too many times. It has to return the record and
/// leave the "cannot run" verdict to `blocked_reason`.
#[tokio::test]
async fn a_parked_task_does_not_hang_its_waiter() {
    let runner = Arc::new(ScriptedRunner::new(vec![(1, 10), (1, 10)]));
    let world = World::open(TempDir::new("parked-waiter"), Some(runner.clone())).await;
    let id = world.create(&two_phase_spec()).await;

    // The state five hard kills leave behind: still dispatchable in shape, but
    // at the restart limit.
    let mut record = world.record(id).await;
    record.restarts = Some(5);
    world
        .scheduler
        .session()
        .set_task(record, Context::background())
        .await
        .expect("stage the parked record");
    world.scheduler.resume();

    let settled = tokio::time::timeout(Duration::from_secs(5), world.scheduler.wait_for_task(id))
        .await
        .expect("a parked task must not hang its waiter")
        .expect("read the parked record");

    assert_eq!(
        world.scheduler.blocked_reason(&settled),
        Some(pir_durable::harness::scheduler::BlockedReason::RestartLimit),
        "the caller learns why the task cannot advance"
    );
    assert_eq!(runner.calls(), 0, "a parked task never dispatches a phase");
}

// ── B4: scheduled continuation ─────────────────────────────────────────────

/// Wait for a record to reach a state, polling the scheduler's own storage.
async fn wait_for_state(
    world: &World,
    id: TaskId,
    matches: impl Fn(&TaskRecord) -> bool,
) -> TaskRecord {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
    loop {
        let record = world.record(id).await;
        if matches(&record) {
            return record;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "task {id} never reached the expected state; last: {:?}",
            record.state
        );
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
}

/// A phase that asks to continue later parks the task **and the phase result is
/// already committed when it does**.
///
/// That is what makes the pause a continuation rather than a retry: a reopen
/// during the sleep sees the phase done and the next one pending, so waking the
/// task never re-runs work that already succeeded.
#[tokio::test]
async fn a_pausing_phase_commits_its_result_before_it_sleeps() {
    let runner = Arc::new(ScriptedRunner::new(vec![(2, 300), (3, 250)]));
    runner.pause_after_call(0, 1_000 + 60_000);
    let world = World::open(TempDir::new("b4-pause"), Some(runner.clone())).await;
    let id = world.create(&two_phase_spec()).await;

    world.scheduler.resume();

    let sleeping = wait_for_state(&world, id, |record| {
        matches!(record.state, TaskState::Sleeping { .. })
    })
    .await;
    let TaskState::Sleeping { until, checkpoint } = sleeping.state else {
        unreachable!("waited for Sleeping")
    };
    assert_eq!(
        until,
        1_000 + 60_000,
        "the phase's requested instant is kept"
    );

    // The first phase is in the committed checkpoint while the task sleeps.
    let committed = TaskCheckpoint::from_value(&checkpoint).expect("the checkpoint reads back");
    assert_eq!(committed.attempts.len(), 1, "{committed:?}");
    assert_eq!(committed.attempts[0].phase, "implement");
    assert_eq!(committed.attempts[0].status, PhaseStatus::Ran);
    assert_eq!(committed.budget.max_turns, 18, "2 turns were debited");
    assert_eq!(committed.budget.max_tokens, 700, "300 tokens were debited");

    // And the second phase has not run: one call, not two.
    assert_eq!(runner.calls(), 1, "a pause is not permission to advance");

    // The clock is still before `until`, so a host wakeup alone must not move it.
    world.scheduler.resume();
    assert!(
        matches!(world.record(id).await.state, TaskState::Sleeping { .. }),
        "a sleep is not woken early"
    );
    assert_eq!(runner.calls(), 1, "a premature wakeup runs nothing");
}

/// Advance the injected clock, wake the task, and it finishes the remaining
/// phase — no process detached, no re-run of the phase that already paused.
#[tokio::test]
async fn the_task_continues_when_the_clock_reaches_the_pause() {
    let runner = Arc::new(ScriptedRunner::new(vec![(2, 300), (3, 250)]));
    runner.pause_after_call(0, 1_000 + 60_000);
    let world = World::open(TempDir::new("b4-resume"), Some(runner.clone())).await;
    let id = world.create(&two_phase_spec()).await;

    world.scheduler.resume();
    wait_for_state(&world, id, |record| {
        matches!(record.state, TaskState::Sleeping { .. })
    })
    .await;

    world.clock.advance(60_000);
    // `resume` is the host wakeup: it makes due sleeps runnable. This is the
    // path the scheduler's own timer takes when the delay is real.
    world.scheduler.resume();

    let record = world.wait_terminal(id).await;
    let view = TaskRecordView::read(&record).expect("the settled record reads back");
    assert_eq!(view.status, TaskStatus::Verified, "{view:?}");
    assert_eq!(
        view.attempts
            .iter()
            .map(|attempt| attempt.phase.as_str())
            .collect::<Vec<_>>(),
        ["implement", "verify"],
        "the paused phase ran once, then the next one"
    );
    assert_eq!(runner.calls(), 2, "the paused phase is not repeated");
    assert_eq!(view.budget.max_turns, 15, "5 turns total, 20 - 5");
    assert_eq!(view.budget.max_tokens, 450, "550 tokens total, 1000 - 550");

    let _ = world.dir;
}

/// A pause survives a reopen: the committed state is `Sleeping`, so a new
/// process does not rerun the phase and does not need the old one's memory.
#[tokio::test]
async fn a_pause_survives_a_reopen() {
    let runner = Arc::new(ScriptedRunner::new(vec![(2, 300), (3, 250)]));
    runner.pause_after_call(0, 1_000 + 60_000);
    let world = World::open(TempDir::new("b4-reopen"), Some(runner.clone())).await;
    let id = world.create(&two_phase_spec()).await;

    world.scheduler.resume();
    wait_for_state(&world, id, |record| {
        matches!(record.state, TaskState::Sleeping { .. })
    })
    .await;

    // Close and reopen the way a process exit does. The clock is carried, so
    // the sleep is still in the future.
    let world = world
        .reopen_with(Arc::new(ScriptedRunner::new(vec![(0, 0)])))
        .await;
    assert!(
        matches!(world.record(id).await.state, TaskState::Sleeping { .. }),
        "the reopen must restore the sleep, not rerun the phase"
    );
    let checkpoint = match world.record(id).await.state {
        TaskState::Sleeping { checkpoint, .. } => checkpoint,
        other => panic!("expected Sleeping, got {other:?}"),
    };
    let read = TaskCheckpoint::from_value(&checkpoint).expect("reads back");
    assert_eq!(read.attempts.len(), 1, "{read:?}");

    world.clock.advance(60_000);
    world.scheduler.resume();
    let record = world.wait_terminal(id).await;
    let view = TaskRecordView::read(&record).expect("reads back");
    assert_eq!(view.status, TaskStatus::Verified, "{view:?}");
    assert_eq!(
        view.attempts
            .iter()
            .map(|attempt| attempt.phase.as_str())
            .collect::<Vec<_>>(),
        ["implement", "verify"],
        "the reopened process ran only the phase that was left"
    );

    let _ = world.dir;
}

/// A terminal phase ignores the pause: a finished record has nothing to wake
/// for, and sleeping it would park a completed task until the timer fired.
#[tokio::test]
async fn a_pause_on_the_last_phase_does_not_sleep_the_task() {
    let runner = Arc::new(ScriptedRunner::new(vec![(1, 100), (1, 100)]));
    runner.pause_after_call(1, 1_000 + 60_000);
    let world = World::open(TempDir::new("b4-terminal"), Some(runner.clone())).await;
    let id = world.create(&two_phase_spec()).await;

    let view = world.run_to_terminal(id).await;
    assert_eq!(view.status, TaskStatus::Verified, "{view:?}");
    assert!(
        matches!(world.record(id).await.state, TaskState::Terminal { .. }),
        "the last phase's pause must not leave a finished task sleeping"
    );
}
