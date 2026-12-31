//! Production host for the durable `pir.task` record.
//!
//! The durable crate deliberately knows nothing about the engine. This module is
//! the engine-side adapter: it supplies a [`PhaseRunner`] and owns the small
//! Harness lifecycle needed to create, resume, and settle one task.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use crate::agent::tool_execution::ToolRegistry;
use crate::agent_session::{AgentSession, AgentSessionConfig};
use crate::ai::provider::ProviderRegistry;
use crate::coding_agent::tool_selection::ToolSelection;
use crate::compaction::CompactionConfig;
use crate::config::settings::PerformanceSettings;
use crate::extensions::ExtensionHandle;
use crate::session_manager::{SessionManager, SessionWriterLock};
use pir_ai_types::{AbortSignal, AssistantMessage, Model, StopReason, ThinkingLevel};

use pir_durable::harness::harness::{Harness, HarnessError, HarnessOptions};
use pir_durable::harness::scheduler::TaskScheduler;
use pir_durable::harness::task::Task;
use pir_durable::harness::task_record::{
    task_record_task, CheckSpec, PhaseOutcome, PhaseRunFuture, PhaseRunner, PhaseSpend, TaskBudget,
    TaskCheckpoint, TaskPhase, TaskRecordView,
};
use pir_durable::session::transaction::{TaskOptions, TaskOwnership};
use pir_durable::{Context, JsonlStorage, Storage, TaskId, TaskRecord};

/// A persistent transcript reused by every task phase.
#[derive(Clone, Debug)]
pub struct SessionTranscript {
    pub path: PathBuf,
    pub dir: PathBuf,
}

/// Inputs used to build an isolated engine session for each durable phase.
#[derive(Clone)]
pub struct TaskSessionSpec {
    pub provider_registry: Arc<ProviderRegistry>,
    pub model: Model,
    pub api_key: Option<String>,
    pub thinking: ThinkingLevel,
    pub tools: ToolRegistry,
    pub compaction: Option<CompactionConfig>,
    pub performance: PerformanceSettings,
    pub default_max_turns: usize,
    pub system_prompt: Option<String>,
    pub append_system_prompt: Vec<String>,
    pub cwd: Option<PathBuf>,
    pub agent_dir: Option<PathBuf>,
    pub extensions: Option<ExtensionHandle>,
    pub tool_selection: Option<ToolSelection>,
    pub transcript: Option<SessionTranscript>,
    pub skills: Vec<crate::skills::SkillInfo>,
    pub prompt_templates: Vec<crate::coding_agent::prompt_templates::PromptTemplate>,
}

/// Optional producer for a phase's absolute continuation instant.
pub type PausePolicy = Arc<dyn Fn(&TaskPhase, PhaseSpend) -> Option<i64> + Send + Sync>;

/// Host configuration for one durable task store.
pub struct TaskHostConfig {
    pub store: PathBuf,
    pub session: TaskSessionSpec,
    pub lane: Option<String>,
    pub lane_reason: Option<String>,
    pub now: Option<Arc<dyn Fn() -> i64 + Send + Sync>>,
    pub timers: Option<pir_durable::Timers>,
    pub pause: Option<PausePolicy>,
}

impl std::fmt::Debug for TaskHostConfig {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("TaskHostConfig")
            .field("store", &self.store)
            .field("lane", &self.lane)
            .field("lane_reason", &self.lane_reason)
            .finish_non_exhaustive()
    }
}

#[derive(Debug, thiserror::Error)]
pub enum TaskHostError {
    #[error("invalid task specification: {0}")]
    Spec(#[from] pir_durable::harness::task_record::TaskSpecError),
    #[error("durable host error: {0}")]
    Harness(#[from] HarnessError),
    #[error("durable storage error: {0}")]
    Storage(#[from] pir_durable::StorageError),
    #[error("task record definition is unavailable")]
    MissingDefinition,
    #[error("task id is not valid: {0}")]
    InvalidTaskId(String),
    #[error("durable task store is already in use: {0}")]
    StoreInUse(PathBuf),
    #[error("engine phase failed: {0}")]
    Engine(String),
}

/// A settled durable task and its decoded view.
pub struct TaskRunOutcome {
    pub id: TaskId,
    pub record: TaskRecord,
    pub view: TaskRecordView,
}

/// Engine implementation of the durable phase seam.
pub struct EnginePhaseRunner {
    session: Arc<TaskSessionSpec>,
    pause: Option<PausePolicy>,
    /// Armed by [`TaskHost::resume_task`]: the task was interrupted, so the
    /// next phase the scheduler dispatches restarts work whose prompt is
    /// already in the transcript (and whose side effects may already have
    /// landed). Taken once (`swap`) so only that restart gets the notice.
    resume_notice: Arc<AtomicBool>,
}

impl EnginePhaseRunner {
    pub fn new(session: TaskSessionSpec, pause: Option<PausePolicy>) -> Self {
        Self {
            session: Arc::new(session),
            pause,
            resume_notice: Arc::new(AtomicBool::new(false)),
        }
    }

    /// Mark the next dispatched phase as the resume of an interrupted run.
    pub fn arm_resume_notice(&self) {
        self.resume_notice.store(true, Ordering::SeqCst);
    }
}

/// Build one phase's user prompt.
///
/// `resumed` is set when the scheduler re-dispatches a phase after an
/// interrupted run: the transcript already holds this exact prompt from the
/// killed attempt, and that attempt may already have applied its side effects.
/// The repeat is kept (the transcript is append-only evidence), but it is
/// labelled, so the model inspects the current state instead of re-running
/// blind — the measured failure was a model that only avoided a second append
/// because it happened to notice the repetition.
fn phase_prompt(phase: &TaskPhase, checks: &[CheckSpec], resumed: bool) -> String {
    let base = if checks.is_empty() {
        format!("Phase `{}`:\n{}", phase.name, phase.instruction)
    } else {
        let checks = checks
            .iter()
            .map(|check| format!("- `{}` (in {})", check.command, check.cwd))
            .collect::<Vec<_>>()
            .join("\n");
        format!(
            "Phase `{}`:\n{}\n\nAcceptance checks (run after this phase; the task is \
             only complete when they pass):\n{}",
            phase.name, phase.instruction, checks
        )
    };
    if !resumed {
        return base;
    }
    format!(
        "Resuming phase `{}` after an interrupted run. The prompt below repeats the one the \
         interrupted attempt received, and that attempt may already have applied part of it — \
         inspect the current state before repeating any side effect, then continue from where it \
         stopped.\n\n{}",
        phase.name, base
    )
}

impl PhaseRunner for EnginePhaseRunner {
    fn run_phase<'a>(
        &'a self,
        phase: &'a TaskPhase,
        // The objective is already the transcript's opening user message, so a
        // phase prompt does not restate it (see the prompt construction below).
        // The parameter stays: it is the `PhaseRunner` contract every runner
        // receives.
        _objective: &'a str,
        budget: &'a TaskBudget,
        checks: &'a [CheckSpec],
        context: Context,
    ) -> PhaseRunFuture<'a> {
        let phase = phase.clone();
        let budget = *budget;
        let checks = checks.to_vec();
        let session = Arc::clone(&self.session);
        let pause = self.pause.clone();
        let resume_notice = Arc::clone(&self.resume_notice);
        Box::pin(async move {
            let context_signal = context.signal().cloned();
            // A cancelled phase never starts a provider turn; settle now so the
            // record is not left waiting on a stop the user already asked for.
            if context_signal
                .as_ref()
                .is_some_and(|signal| signal.is_aborted())
            {
                return Ok(PhaseOutcome::cancelled(0, 0));
            }
            let performance = authoritative_performance(&session.performance, &budget);
            let max_turns = if budget.max_turns == u64::MAX {
                session.default_max_turns
            } else {
                budget.max_turns.min(usize::MAX as u64) as usize
            };
            let transcript = match session.transcript.as_ref() {
                Some(transcript) => Some(
                    SessionManager::open_with(&transcript.path, Some(&transcript.dir), None)
                        .map_err(|error| error.to_string())?,
                ),
                None => None,
            };
            let agent = if let Some(agent_dir) = session.agent_dir.as_ref() {
                AgentSession::new_arc_with_agent_dir(
                    AgentSessionConfig {
                        provider_registry: Arc::clone(&session.provider_registry),
                        model: session.model.clone(),
                        api_key: session.api_key.clone(),
                        thinking: session.thinking,
                        tools: session.tools.clone(),
                        session: transcript,
                        compaction: session.compaction.clone(),
                        max_turns: max_turns.max(1),
                        performance,
                        system_prompt: session.system_prompt.clone(),
                        cwd: session.cwd.clone(),
                        event_stream: None,
                        extensions: session.extensions.clone(),
                        tool_selection: session.tool_selection.clone(),
                        phone_child: None,
                    },
                    agent_dir.clone(),
                )
            } else {
                AgentSession::new_arc(AgentSessionConfig {
                    provider_registry: Arc::clone(&session.provider_registry),
                    model: session.model.clone(),
                    api_key: session.api_key.clone(),
                    thinking: session.thinking,
                    tools: session.tools.clone(),
                    session: transcript,
                    compaction: session.compaction.clone(),
                    max_turns: max_turns.max(1),
                    performance,
                    system_prompt: session.system_prompt.clone(),
                    cwd: session.cwd.clone(),
                    event_stream: None,
                    extensions: session.extensions.clone(),
                    tool_selection: session.tool_selection.clone(),
                    phone_child: None,
                })
            };
            if !session.skills.is_empty() || !session.prompt_templates.is_empty() {
                agent
                    .set_prompt_resources(session.skills.clone(), session.prompt_templates.clone());
            }
            if !session.append_system_prompt.is_empty() {
                agent.apply_prompt_overrides(None, session.append_system_prompt.clone());
            }
            // The runtime is shared by every phase: this phase's host may tear
            // down its native plugins/MCP manager, but must not stop the JS
            // actor that later phases still use.
            if let Some(host) = agent.plugin_host() {
                host.mark_js_shared();
            }
            // Every watcher spawned for this phase is aborted on every exit,
            // including a dropped future: the guard's `Drop` is the one path
            // `settle_phase` cannot miss.
            let mut watchers = Watchers::default();
            watchers.spawn(context_signal.as_ref().map(|signal| {
                let signal = Arc::clone(signal);
                let agent = Arc::clone(&agent);
                async move {
                    signal.cancelled().await;
                    agent.abort();
                }
            }));
            // The final phase is the one whose work the declared checks judge,
            // so tell it what will be run: a model that knows the acceptance
            // command can verify itself before finishing instead of being
            // marked `CheckFailed` after a completed phase.
            //
            // The objective is NOT repeated here: it is the transcript's
            // opening user message, and every phase's request already carries
            // it. Restating it would spend prompt tokens per phase on text the
            // model has already read, and would drift if the two spellings
            // ever diverged.
            let resumed = resume_notice.swap(false, Ordering::SeqCst);
            let prompt = phase_prompt(&phase, &checks, resumed);
            let message = match agent.prompt(&prompt, Arc::new(|_| {})).await {
                Ok(message) => message,
                Err(error) => {
                    let (turns, tokens) = phase_spend(&agent);
                    return settle_phase(
                        &agent,
                        watchers,
                        failed_for_context(&context_signal, turns, tokens, error.to_string()),
                    )
                    .await;
                }
            };
            let (mut turns, mut tokens) = phase_spend_or(&agent, &message);
            // A stop the caller asked for is a cancellation, whichever way the
            // provider rendered it; only a genuine provider failure is a
            // `Failed`.
            if context_signal
                .as_ref()
                .is_some_and(|signal| signal.is_aborted())
            {
                return settle_phase(&agent, watchers, PhaseOutcome::cancelled(turns, tokens))
                    .await;
            }
            if matches!(
                message.stop_reason,
                StopReason::Error | StopReason::Aborted | StopReason::Length
            ) {
                let note = message
                    .error_message
                    .clone()
                    .unwrap_or_else(|| format!("agent stopped with {}", message.stop_reason));
                return settle_phase(&agent, watchers, exhaust_or_fail(turns, tokens, note)).await;
            }
            let mut outcome = PhaseOutcome::ran(turns, tokens);
            let check_agent_dir = session
                .agent_dir
                .clone()
                .unwrap_or_else(crate::coding_agent::context::agent_dir);
            let session_cwd = session.cwd.clone();
            'checks: for check in &checks {
                let mut attempt = 0usize;
                loop {
                    if context_signal
                        .as_ref()
                        .is_some_and(|signal| signal.is_aborted())
                    {
                        return settle_phase(
                            &agent,
                            watchers,
                            PhaseOutcome::cancelled(turns, tokens),
                        )
                        .await;
                    }
                    let check_cwd = resolve_check_cwd(check, session_cwd.as_deref());
                    let check_abort = context_signal
                        .as_ref()
                        .map(|signal| signal.as_ref().clone());
                    match run_check(check, &check_agent_dir, &check_cwd, check_abort).await {
                        Ok(()) => continue 'checks,
                        Err(CheckExecutionError::Aborted) => {
                            return settle_phase(
                                &agent,
                                watchers,
                                PhaseOutcome::cancelled(turns, tokens),
                            )
                            .await;
                        }
                        Err(CheckExecutionError::TimedOut(note)) => {
                            return settle_phase(
                                &agent,
                                watchers,
                                PhaseOutcome::failed(turns, tokens, note),
                            )
                            .await;
                        }
                        Err(CheckExecutionError::Failed(note)) => {
                            // One repair turn inside the SAME session: the model
                            // already holds the work it just did, so this is far
                            // cheaper and more accurate than failing the task and
                            // asking a human — or a fresh resume — to retry.
                            //
                            // It draws from the SAME task budget as a phase, so a
                            // task whose turns or tokens are gone cannot spend one
                            // more model call on a repair. Measured before this
                            // check: `--budget-turns 1` with a failing check made
                            // TWO requests while reporting `remaining_turns=0`.
                            if attempt >= TASK_CHECK_REPAIR_ATTEMPTS
                                || budget_is_spent(&budget, turns, tokens)
                            {
                                outcome.status =
                                    pir_durable::harness::task_record::PhaseStatus::CheckFailed;
                                outcome.note = Some(if attempt >= TASK_CHECK_REPAIR_ATTEMPTS {
                                    note
                                } else {
                                    format!("{note} (no repair turn: the task budget is spent)")
                                });
                                break 'checks;
                            }
                            attempt += 1;
                            let repair = format!(
                                "The acceptance check `{}` failed:\n{}\n\nFix the work in this \
                                 workspace so it passes, then reply with a one-line summary. Do \
                                 not change unrelated files.",
                                check.command,
                                note.trim()
                            );
                            match agent.prompt(&repair, Arc::new(|_| {})).await {
                                Ok(message) => {
                                    let (more_turns, more_tokens) =
                                        phase_spend_or(&agent, &message);
                                    turns = turns.saturating_add(more_turns);
                                    tokens = tokens.saturating_add(more_tokens);
                                    outcome = PhaseOutcome::ran(turns, tokens);
                                    if matches!(
                                        message.stop_reason,
                                        StopReason::Error
                                            | StopReason::Aborted
                                            | StopReason::Length
                                    ) {
                                        let reason =
                                            message.error_message.clone().unwrap_or_else(|| {
                                                format!(
                                                    "agent stopped with {}",
                                                    message.stop_reason
                                                )
                                            });
                                        return settle_phase(
                                            &agent,
                                            watchers,
                                            exhaust_or_fail(turns, tokens, reason),
                                        )
                                        .await;
                                    }
                                }
                                Err(error) => {
                                    let (more_turns, more_tokens) = phase_spend(&agent);
                                    turns = turns.saturating_add(more_turns);
                                    tokens = tokens.saturating_add(more_tokens);
                                    return settle_phase(
                                        &agent,
                                        watchers,
                                        failed_for_context(
                                            &context_signal,
                                            turns,
                                            tokens,
                                            error.to_string(),
                                        ),
                                    )
                                    .await;
                                }
                            }
                            // The next loop iteration re-runs this same check.
                        }
                    }
                }
            }
            // Final late-abort check before reporting a completed phase: an
            // abort that landed while the checks ran must not be recorded as
            // `Ran`, or a resumable stop would look like finished work.
            if context_signal
                .as_ref()
                .is_some_and(|signal| signal.is_aborted())
            {
                return settle_phase(&agent, watchers, PhaseOutcome::cancelled(turns, tokens))
                    .await;
            }
            // A phase that finished its work is `Ran` even when it spent the
            // last of the task budget. Whether the task still has budget for a
            // remaining phase is the record's decision (`status_after`), so a
            // successful final phase that lands exactly on the cap still
            // verifies instead of being reclassified as out-of-budget here.
            if let Some(until) = pause
                .as_ref()
                .and_then(|callback| callback(&phase, spend_of(turns, tokens)))
            {
                outcome = outcome.then_pause_until(until);
            }
            settle_phase(&agent, watchers, outcome).await
        })
    }
}

/// The performance settings the task budget allows, not the profile's defaults.
///
/// The record's budget is the task-wide authority: an `efficient` profile must
/// not silently cap a phase below what the task declared, nor shrink the turn
/// count. Every implicit profile cap is replaced with an explicit value derived
/// from `budget`, and an uncapped task (`max_tokens == 0`, `max_turns == u64::MAX`)
/// keeps its unlimited sentinel.
///
/// Exposed for hosts and regression tests: the task budget wins over the
/// profile's implicit caps, while an explicit smaller user cap is preserved.
pub fn phase_performance_for_task(
    base: &PerformanceSettings,
    budget: &TaskBudget,
) -> PerformanceSettings {
    authoritative_performance(base, budget)
}

fn authoritative_performance(
    base: &PerformanceSettings,
    budget: &TaskBudget,
) -> PerformanceSettings {
    let mut performance = base.clone();
    // Tokens: the record's remaining amount is the cap, full stop. A user who
    // configured a SMALLER explicit cap keeps it (the record's budget is an
    // upper bound, not a floor); the profile's implicit 250k does not apply.
    performance.max_total_tokens = Some(match (base.max_total_tokens, budget.max_tokens) {
        (_, 0) => match base.max_total_tokens {
            Some(configured) if configured > 0 => configured,
            _ => 0,
        },
        (Some(configured), remaining) if configured > 0 => configured.min(remaining),
        (_, remaining) => remaining,
    });
    // Turns: `TaskBudget::max_turns` already capped the session's `max_turns`
    // in `run_phase`; clear the profile's hard budget so it cannot impose a
    // second, hidden cap on top of it (0 means "keep the host's cap").
    performance.hard_turn_budget = Some(0);
    // The soft budget is a nudge, not a stop: keep the profile's effective
    // nudge (24 under `efficient`) but never let it exceed the turns left.
    if budget.max_turns != u64::MAX {
        let remaining = budget.max_turns.min(usize::MAX as u64) as usize;
        let nudge = base.effective_soft_turn_budget();
        performance.soft_turn_budget = (nudge > 0).then(|| nudge.min(remaining));
    }
    performance
}

/// Turns and tokens the phase actually spent, from the session's diagnostics.
fn phase_spend(agent: &AgentSession) -> (u64, u64) {
    let diagnostics = agent.last_run_diagnostics();
    let turns = diagnostics
        .as_ref()
        .map(|value| value.total.turns as u64)
        .unwrap_or(0);
    let tokens = diagnostics
        .as_ref()
        .map(|value| value.total.usage.total_tokens)
        .unwrap_or(0);
    (turns, tokens)
}

/// [`phase_spend`], falling back to the terminal message's usage for tokens when
/// diagnostics did not record them.
fn phase_spend_or(agent: &AgentSession, message: &AssistantMessage) -> (u64, u64) {
    let (turns, tokens) = phase_spend(agent);
    (turns, tokens.max(message.usage.total_tokens))
}

fn spend_of(turns: u64, tokens: u64) -> PhaseSpend {
    PhaseSpend { turns, tokens }
}

/// Classify a provider terminal as a budget verdict when its text names one of
/// the engine's own run-cap messages, otherwise as an ordinary failure.
///
/// The record's budget is authoritative, so a phase that ended on the engine's
/// cumulative-token or turn cap is [`PhaseStatus::BudgetExhausted`] — the status
/// the record already maps to [`pir_durable::harness::task_record::TaskStatus::OutOfBudget`].
/// A real provider error (auth, transport, a truncated `Length` stop, …) is still
/// a `Failed`: only a *recognizable* exhaustion is reclassified.
fn exhaust_or_fail(turns: u64, tokens: u64, note: String) -> PhaseOutcome {
    let is_cap = note.contains(crate::agent::agent_loop::TURN_CAP_ERROR_PREFIX)
        || note.contains("cumulative token budget reached")
        || note.contains("turn limit reached");
    if is_cap {
        PhaseOutcome::budget_exhausted(turns, tokens, note)
    } else {
        PhaseOutcome::failed(turns, tokens, note)
    }
}

/// An error outcome, classified as cancellation when the caller's signal is set.
fn failed_for_context(
    signal: &Option<Arc<AbortSignal>>,
    turns: u64,
    tokens: u64,
    note: String,
) -> PhaseOutcome {
    if signal.as_ref().is_some_and(|signal| signal.is_aborted()) {
        PhaseOutcome::cancelled(turns, tokens)
    } else {
        PhaseOutcome::failed(turns, tokens, note)
    }
}

/// Spawned watchers that must not outlive the phase that started them.
///
/// Every exit path (success, failure, cancellation and a dropped future) drops
/// the running phase, so this guard is the last line of defence: `Drop` aborts
/// whatever is still live. `settle_phase` also aborts eagerly. The only watcher
/// today is the phase's abort forwarder; the acceptance checks race their own
/// signal instead of spawning one.
#[derive(Default)]
struct Watchers(Vec<tokio::task::JoinHandle<()>>);

impl Watchers {
    /// Spawn a watcher from an optional future, keeping its handle for cleanup.
    fn spawn<F>(&mut self, future: Option<F>)
    where
        F: std::future::Future<Output = ()> + Send + 'static,
    {
        if let Some(future) = future {
            self.0.push(tokio::spawn(future));
        }
    }

    /// abort every live watcher now.
    fn abort_all(&mut self) {
        for watcher in self.0.drain(..) {
            watcher.abort();
        }
    }
}

impl Drop for Watchers {
    fn drop(&mut self) {
        self.abort_all();
    }
}

/// End one phase's session: stop the abort watcher, then run the plugin
/// host's native `session_shutdown`/MCP teardown. The JS actor stays alive
/// (`mark_js_shared`), so later phases reuse the same runtime and
/// `TaskHost::close` performs the single real shutdown.
async fn settle_phase(
    agent: &AgentSession,
    mut watchers: Watchers,
    outcome: PhaseOutcome,
) -> Result<PhaseOutcome, String> {
    watchers.abort_all();
    agent.shutdown().await;
    Ok(outcome)
}

fn resolve_check_cwd(check: &CheckSpec, session_cwd: Option<&Path>) -> PathBuf {
    let cwd = Path::new(&check.cwd);
    if cwd.is_absolute() {
        cwd.to_path_buf()
    } else {
        session_cwd
            .map(|base| base.join(cwd))
            .unwrap_or_else(|| cwd.to_path_buf())
    }
}

const TASK_CHECK_TIMEOUT: Duration = Duration::from_secs(10 * 60);

/// How much of a failed check's output reaches the durable record, the
/// diagnostic line and the model's repair prompt. A check that dumps a large
/// log still has to say *what* failed, not repeat the whole log three times.
const TASK_CHECK_OUTPUT_CHARS: usize = 2_000;

/// Repair turns allowed per failed acceptance check before the phase is
/// recorded `CheckFailed`. One is deliberate: the model already has the failed
/// work in context, so a single targeted fix covers the common case without
/// turning a hopeless check into an unbounded loop.
const TASK_CHECK_REPAIR_ATTEMPTS: usize = 1;

/// Whether nothing is left of the task budget for one more model call.
///
/// `budget` is what the phase was handed (the task's REMAINING allowance), and
/// `spent_*` is what this phase has used so far. A saturating comparison keeps
/// an overspent phase (`spent > budget`, from a single indivisible turn) on the
/// "spent" side rather than wrapping around to "plenty left".
///
/// `#[doc(hidden)]` test seam: the boundary cases live in
/// `tests/suites/coding_agent_units.rs` (inline tests are forbidden in `src/`).
#[doc(hidden)]
pub fn budget_is_spent(budget: &TaskBudget, spent_turns: u64, spent_tokens: u64) -> bool {
    let turns_gone = budget.max_turns != u64::MAX && spent_turns >= budget.max_turns;
    let tokens_gone = budget.max_tokens > 0 && spent_tokens >= budget.max_tokens;
    turns_gone || tokens_gone
}

enum CheckExecutionError {
    Aborted,
    Failed(String),
    TimedOut(String),
}

async fn run_check(
    check: &CheckSpec,
    agent_dir: &Path,
    check_cwd: &Path,
    external_abort: Option<AbortSignal>,
) -> Result<(), CheckExecutionError> {
    // The external cancellation is raced against the check itself instead of
    // being forwarded by a spawned watcher: a watcher would outlive this call
    // (it waits on a signal that may never fire), so a phase with N checks
    // accumulated N parked tasks that only `settle_phase` cleared.
    //
    // The check gets no abort signal of its own: both exits here drop its
    // future, and `run_shell_command`'s `ShellTreeKill` guard kills the whole
    // process tree from `Drop` — the documented path for a `select!` losing
    // its consumer.
    let cancelled = async {
        match external_abort {
            Some(external) => external.cancelled().await,
            // No external signal: never win the race.
            None => std::future::pending::<()>().await,
        }
    };
    let outcome = tokio::select! {
        biased;
        () = cancelled => None,
        result = tokio::time::timeout(
            TASK_CHECK_TIMEOUT,
            crate::agent_session::bash::run_shell_command(
                &check.command,
                check_cwd,
                agent_dir,
                None,
                None,
            ),
        ) => Some(result),
    };
    let Some(result) = outcome else {
        return Err(CheckExecutionError::Aborted);
    };
    let result = match result {
        Ok(result) => result,
        // The timeout dropped the check's future, so its process tree is
        // already being torn down by `ShellTreeKill`.
        Err(_) => {
            return Err(CheckExecutionError::TimedOut(format!(
                "check {:?} timed out",
                check.command
            )));
        }
    };
    if result.cancelled {
        return Err(CheckExecutionError::Aborted);
    }
    match result.exit_code {
        Some(0) => Ok(()),
        // The output is model- and user-facing text that also lands in the
        // durable record, so it is bounded: a check that prints megabytes must
        // not bloat the checkpoint or the terminal just to say it failed.
        Some(code) => Err(CheckExecutionError::Failed(format!(
            "check {:?} exited {code}: {}",
            check.command,
            crate::text::truncate_chars_with_marker(result.output.trim(), TASK_CHECK_OUTPUT_CHARS)
        ))),
        None => Err(CheckExecutionError::Failed(format!(
            "check {:?} did not complete: {}",
            check.command,
            crate::text::truncate_chars_with_marker(result.output.trim(), TASK_CHECK_OUTPUT_CHARS)
        ))),
    }
}

/// A held exclusive claim on one durable task-store directory.
pub struct TaskStoreLock {
    store: PathBuf,
    lock: Option<SessionWriterLock>,
}

impl TaskStoreLock {
    /// Acquire the standard session-writer lock for a durable store, rejecting
    /// a live owner rather than allowing two JSONL recovery/append writers.
    pub fn acquire(store: &Path) -> Result<Self, TaskHostError> {
        // A regular file where the store directory belongs is the one mistake a
        // user makes with `--task-store` that `create_dir_all` reports as a
        // localized OS error (`当文件已存在时… (os error 183)`) underneath an
        // "engine phase failed" prefix — neither names the path or the problem.
        // `symlink_metadata`, not `exists`: a dangling symlink must be reported
        // as the non-directory it is, not silently retried as "not found".
        if store
            .symlink_metadata()
            .is_ok_and(|metadata| !metadata.is_dir())
        {
            return Err(TaskHostError::Engine(format!(
                "task store {} exists and is not a directory; point --task-store at a \
                 writable directory (or omit it to use <session-dir>/tasks)",
                store.display()
            )));
        }
        std::fs::create_dir_all(store).map_err(|error| {
            TaskHostError::Engine(format!("create task store {}: {error}", store.display()))
        })?;
        let lock_path = store.join(".task.lock");
        let lock = match SessionWriterLock::acquire_at(lock_path.clone()) {
            Some(lock) => lock,
            None if lock_path.is_file() => return Err(TaskHostError::StoreInUse(lock_path)),
            None => {
                // `acquire_at` returns `None` for both "another writer holds
                // it" (handled above) and any I/O failure, so a read-only
                // store directory reported only "cannot create task store
                // lock <path>" with no cause. Probe the directory so the error
                // names the actual problem — a permissions issue is the user's
                // to fix and the OS text is the only thing that says so.
                let probe = store.join(".task.lock.write-probe");
                let cause = match std::fs::File::create(&probe) {
                    Ok(file) => {
                        drop(file);
                        let _ = std::fs::remove_file(&probe);
                        "the lock could not be created; check the store permissions".to_owned()
                    }
                    Err(error) => format!("the store directory is not writable: {error}"),
                };
                return Err(TaskHostError::Engine(format!(
                    "cannot create task store lock {}: {cause}",
                    lock_path.display()
                )));
            }
        };
        Ok(Self {
            store: store.to_path_buf(),
            lock: Some(lock),
        })
    }

    /// Directory protected by this claim.
    pub fn store(&self) -> &Path {
        &self.store
    }

    /// Release the claim early; drop also releases it.
    pub fn release(&mut self) {
        self.lock.take();
    }
}

impl Drop for TaskStoreLock {
    fn drop(&mut self) {
        self.release();
    }
}

/// Advisory lane metadata for a task, computed with the same pure sizer the
/// mode plugin uses. This records a label; it does not select a mode lane or
/// enable D1/D4.
#[cfg(feature = "subagent")]
pub fn advisory_lane(objective: &str, phases: &[TaskPhase]) -> Option<(String, String)> {
    let prompt = format!(
        "{objective}\n{}",
        phases
            .iter()
            .map(|phase| phase.instruction.as_str())
            .collect::<Vec<_>>()
            .join("\n")
    );
    let size =
        crate::plugins::builtin::mode::size_task(&crate::plugins::builtin::mode::TaskInputs {
            named_files: Vec::new(),
            touched_modules: 0,
            prompt_shape: crate::plugins::builtin::mode::PromptShape::from_prompt(&prompt),
            failed_attempts: None,
        });
    Some((size.label().to_owned(), size.reason().to_owned()))
}

/// A `Drop`-safe handle to the host's process resources.
///
/// `Drop` cannot await, so a host dropped without a completed `close()` spawns
/// the same teardown on the current runtime and releases the store lock only
/// after storage is closed — never before, or another process could claim a
/// store this process is still writing. The lock doubles as the "teardown
/// finished" marker, so a `close()` cancelled mid-await cannot leave the store
/// claimed. `Harness::close` and the extension shutdown are idempotent, so an
/// explicit `close` and this fallback can meet safely.
struct TaskHostGuard {
    store_lock: Mutex<Option<TaskStoreLock>>,
    harness: Harness,
    extensions: Option<ExtensionHandle>,
}

impl Drop for TaskHostGuard {
    fn drop(&mut self) {
        let Some(lock) = self
            .store_lock
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .take()
        else {
            // `close()` already took the lock: it ran to completion.
            return;
        };
        let extensions = self.extensions.take();
        let Ok(runtime) = tokio::runtime::Handle::try_current() else {
            // Process shutdown: storage cannot be flushed asynchronously, so
            // release the claim and let the OS reclaim the actor.
            crate::ext_diag!(
                "[task] TaskHost dropped outside a runtime; the store lock is released \
                 without a final flush"
            );
            drop(lock);
            return;
        };
        crate::ext_diag!("[task] TaskHost dropped without close(); closing best-effort");
        let harness = self.harness.clone();
        runtime.spawn(async move {
            let _ = harness.close().await;
            if let Some(runtime) = extensions {
                let _ = runtime.shutdown().await;
            }
            // Last: the store must not be claimable while this process may
            // still hold open JSONL handles.
            drop(lock);
        });
    }
}

pub struct TaskHost {
    guard: TaskHostGuard,
    definition: Arc<dyn pir_durable::harness::task::ErasedTask>,
    config: TaskHostConfig,
    runner: Arc<EnginePhaseRunner>,
}

impl TaskHost {
    pub async fn open(config: TaskHostConfig) -> Result<Self, TaskHostError> {
        let store_lock = TaskStoreLock::acquire(&config.store)?;
        Self::open_with_store_lock(config, store_lock).await
    }

    /// Open while retaining a store lock acquired before the host began any
    /// session/transcript setup (the CLI uses this to serialize pointer writes).
    pub async fn open_with_store_lock(
        config: TaskHostConfig,
        store_lock: TaskStoreLock,
    ) -> Result<Self, TaskHostError> {
        if store_lock.store() != config.store {
            return Err(TaskHostError::Engine(format!(
                "task store lock is for {}, not {}",
                store_lock.store().display(),
                config.store.display()
            )));
        }
        // The production store opts into fsync: a commit writes every sidecar
        // line BEFORE its marker, and with an unsynced store a power loss can
        // leave a complete marker whose required sidecar never reached disk.
        // Recovery cannot replay that marker, so an unsynced store is not
        // "lose the last batch" but "the whole store never opens again".
        let storage: Arc<dyn Storage> = Arc::new(
            JsonlStorage::open_with_options(
                &config.store,
                pir_durable::JsonlStorageOptions { fsync: true },
            )
            .await?,
        );
        let runner = Arc::new(EnginePhaseRunner::new(
            config.session.clone(),
            config.pause.clone(),
        ));
        let task: Task = task_record_task(Some(Arc::clone(&runner) as Arc<dyn PhaseRunner>))?;
        let harness = Harness::open(
            storage,
            HarnessOptions {
                registry: Some(Arc::new(pir_durable::harness::create_registry())),
                tasks: vec![task.clone()],
                now: config.now.clone(),
                timers: config.timers.clone(),
                // The record reports WHY a phase failed (a failed check's
                // output, a fault, a provider stop) through this sink. Without
                // it the host only learned the settled status, so a CLI user
                // saw "did not verify" with no cause.
                on_report: Some(Arc::new(|message: &str, _info| {
                    eprintln!("task: {message}");
                })),
                ..HarnessOptions::default()
            },
            Context::background(),
        )
        .await?;
        let definition = Arc::new(task).erased_shared();
        let guard = TaskHostGuard {
            store_lock: Mutex::new(Some(store_lock)),
            harness,
            extensions: config.session.extensions.clone(),
        };
        Ok(Self {
            guard,
            definition,
            config,
            runner,
        })
    }

    pub async fn run_task(
        &self,
        spec: pir_durable::harness::task_record::TaskSpec,
    ) -> Result<TaskRunOutcome, TaskHostError> {
        spec.validate()?;
        // One conversation per store, not one per run: the root conversation is
        // created once and reused, so a long-lived task store does not grow a
        // conversation (plus its five built-in documents) for every task.
        let conversation = self.guard.harness.root(Context::background()).await?;
        let mut checkpoint = TaskCheckpoint::start(&spec);
        checkpoint.lane = self.config.lane.clone();
        checkpoint.lane_reason = self.config.lane_reason.clone();
        let id = self
            .guard
            .harness
            .scheduler()
            .create_task(
                &self.definition,
                checkpoint.to_value(),
                TaskOptions {
                    conversation_id: Some(conversation.id()),
                    ownership: TaskOwnership::Conversation,
                    ..TaskOptions::default()
                },
            )
            .await?;
        self.guard.harness.resume()?;
        let record = self.guard.harness.scheduler().wait_for_task(id).await?;
        let view = TaskRecordView::read(&record)
            .map_err(|error| TaskHostError::Engine(error.to_string()))?;
        Ok(TaskRunOutcome { id, record, view })
    }

    pub async fn resume_task(&self, id: TaskId) -> Result<TaskRunOutcome, TaskHostError> {
        // The interrupted attempt's phase prompt is already in the transcript.
        // Arm the notice so the phase that `resume` re-dispatches is labelled
        // as a repeat instead of silently arriving twice.
        self.runner.arm_resume_notice();
        self.guard.harness.resume()?;
        let record = self.guard.harness.scheduler().wait_for_task(id).await?;
        let view = TaskRecordView::read(&record)
            .map_err(|error| TaskHostError::Engine(error.to_string()))?;
        Ok(TaskRunOutcome { id, record, view })
    }

    pub fn scheduler(&self) -> &TaskScheduler {
        self.guard.harness.scheduler()
    }

    /// Clear a task's restart count so the scheduler dispatches it again.
    ///
    /// A task at `settings.restartLimit` is parked and never advances on its
    /// own; this is the only way back, and without it a host can do nothing
    /// for a store the crash-loop guard tripped.
    pub async fn retry_task(&self, id: TaskId) -> Result<(), TaskHostError> {
        Ok(self.guard.harness.retry_task(id).await?)
    }

    pub fn phase_runner(&self) -> Arc<dyn PhaseRunner> {
        self.runner.clone()
    }

    pub async fn close(&self) -> Result<(), TaskHostError> {
        let harness = self.guard.harness.close().await;
        // Phase hosts mark the runtime shared, so this is the one shutdown that
        // stops the JS actor and emits its `session_shutdown`.
        if let Some(runtime) = self.guard.extensions.clone() {
            if let Err(error) = runtime.shutdown().await {
                crate::ext_diag!("[ext] task runtime shutdown failed: {error}");
            }
        }
        // Taking the lock is the "teardown finished" marker the guard's `Drop`
        // reads: a close cancelled before this point still falls back to it.
        self.guard
            .store_lock
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .take();
        harness?;
        Ok(())
    }
}

pub async fn run_task(
    config: TaskHostConfig,
    spec: pir_durable::harness::task_record::TaskSpec,
) -> Result<TaskRunOutcome, TaskHostError> {
    let host = TaskHost::open(config).await?;
    let result = host.run_task(spec).await;
    let close = host.close().await;
    match (result, close) {
        (Ok(value), Ok(())) => Ok(value),
        (Err(error), _) => Err(error),
        (Ok(_), Err(error)) => Err(error),
    }
}

#[cfg(test)]
mod phase_prompt_tests {
    use super::*;

    #[test]
    fn fresh_prompt_keeps_the_historical_shape() {
        let phase = TaskPhase::new("p1", "do the thing");
        assert_eq!(
            phase_prompt(&phase, &[], false),
            "Phase `p1`:\ndo the thing"
        );
        let checks = [CheckSpec::new("test -f phase.log", ".")];
        let with_checks = phase_prompt(&phase, &checks, false);
        assert!(with_checks.starts_with("Phase `p1`:\ndo the thing\n\n"));
        assert!(with_checks.contains("- `test -f phase.log` (in .)"));
        assert!(!with_checks.contains("Resuming"));
    }

    #[test]
    fn resumed_prompt_labels_the_repeat_and_keeps_the_phase_text() {
        let phase = TaskPhase::new("p2", "append phase2");
        let checks = [CheckSpec::new("test -f phase.log", ".")];
        let fresh = phase_prompt(&phase, &checks, false);
        let resumed = phase_prompt(&phase, &checks, true);
        assert!(resumed.starts_with("Resuming phase `p2` after an interrupted run."));
        assert!(
            resumed.contains(&fresh),
            "the phase prompt itself is still present: {resumed}"
        );
        assert!(resumed.contains("inspect the current state before repeating"));
    }
}
